//! Stated prices and user-asserted transfer corrections, in the guarded transaction.
use super::{auth, row::{self,Row,number,invalid}, write, ActionParams, App, Ctx, Prepared, WebError};
use crate::{codec, figures::{budget,dec::Dec}, web::{flash,turbo}};
use axum::{extract::{Extension,State,Path},http::{header,HeaderMap,StatusCode},response::{IntoResponse,Response}};
use rusqlite::{Connection,OptionalExtension};
use serde_json::Value;

/// A refused price (invalid, or not one that can be typed): an empty answer, nothing committed or woken.
fn prepared(status:StatusCode)->Prepared {let mut response=(status,[(header::CONTENT_TYPE,"text/vnd.turbo-stream.html")],"").into_response();response.extensions_mut().insert(super::Refused);Prepared{response,jobs:vec![]}}
#[allow(clippy::manual_ok_err)] // Input refusal is a value; SQL and stored-data errors never use this path.
pub(super) fn plain(text:&str)->Option<Dec>{
    let text=crate::web::bot::mcp_input::strip(text);let (whole,part)=text.split_once('.').map_or((text,None),|(a,b)|(a,Some(b)));
    if whole.is_empty() || whole.len()>15 || !whole.bytes().all(|b|b.is_ascii_digit()) || part.is_some_and(|p|p.is_empty() || p.len()>18 || !p.bytes().all(|b|b.is_ascii_digit())){return None}
    match Dec::strict(text){Ok(n)=>Some(n),Err(_)=>None}
}
fn stream(c:&Connection,ctx:&Ctx,owner:i64,ids:&[i64],d:&crate::figures::totals::Denomination)->Result<String,WebError>{
    let mut out=String::new();
    // 2.x reloads WHERE id IN (...) in primary-key order, rather than withdrawal order.
    let mut ids=ids.to_vec();ids.sort_unstable();ids.dedup();
    let labels=row::labels(c,owner)?;
    for id in ids{let row=Row::load(c,owner,id)?.ok_or_else(invalid)?;out.push_str(&turbo::stream("replace",&format!("account_transaction_{id}"),&row::render(c,ctx,&row,d,labels.as_ref(),row::Icon::Inline)?));}
    Ok(out)
}
/// The rows a write re-draws, or the whole page when they would no longer be drawn in the unit the page's form showed
/// (`currency`, its hidden field): a rate that came or went since then would put them under another unit than their
/// table's header. A form without the field (a page from before it) is refreshed whenever no rate is held.
fn redrawn(c:&Connection,ctx:&Ctx,owner:i64,ids:&[i64],shown:&crate::figures::totals::Denomination,unit:Option<&str>,held:bool)->Result<String,WebError>{
    let same=match unit {Some(unit)=>unit==shown.currency,None=>held};
    if same {stream(c,ctx,owner,ids,shown)} else {Ok("<turbo-stream action=\"refresh\"></turbo-stream>".into())}
}
fn unit(params:&Value)->Option<&str>{params.get("currency").and_then(Value::as_str)}
// AccountTransaction save! validations, including required associations, scoped tx_id
// uniqueness and the proposed link. Nothing is persisted until every check passes.
fn validate_save(c:&Connection,row:&Row,linked:Option<i64>)->Result<(),WebError>{
    if row.base.trim().is_empty(){return Err(WebError::RecordInvalid)}
    // #710: an id is unique within its row's account.
    let any=crate::venue_ids::Scope::install(c)?;
    let valid:bool=c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM users WHERE id=?1) AND EXISTS(SELECT 1 FROM exchanges WHERE id=?2) AND NOT EXISTS(SELECT 1 FROM account_transactions other JOIN account_transactions current ON current.id=?3 WHERE other.id<>current.id AND other.user_id=current.user_id AND other.exchange_id=current.exchange_id AND {} IS {} AND {}={})",
        any.row_account("other"),any.row_account("current"),any.row_id("other"),any.row_id("current")),(row.owner,row.exchange,row.id),|r|r.get(0))?;
    if !valid{return Err(WebError::RecordInvalid)}
    // Row::load already requires a present base_amount and parseable transacted_at.
    if let Some(id)=linked{
        let target_owner:Option<i64>=c.query_row("SELECT user_id FROM account_transactions WHERE id=?1",[id],|r|r.get(0)).optional()?;
        let Some(owner)=target_owner else{return Err(WebError::RecordInvalid)};
        let target=Row::load(c,owner,id)?.ok_or(WebError::RecordInvalid)?;
        if target.owner!=row.owner || target.base!=row.base || row.kind!=5 || target.kind!=4 || target.at<row.at || target.amount>row.amount{return Err(WebError::RecordInvalid)}
    }
    Ok(())
}
/// AccountTransaction#set_manual(:price, …) + save!: the stated price as text (2.x's decimal `to_s`), or cleared; written
/// only when it changed, after the model's validations.
pub(super) fn store_price(c:&Connection,owner:i64,now:&str,row:&Row,usd:Option<String>)->Result<(),WebError>{
    let mut manual=row.manual.as_object().cloned().ok_or_else(invalid)?;
    manual.shift_remove("price");
    if let Some(usd)=usd{manual.insert("price".into(),Value::String(usd));}
    let manual=Value::Object(manual);
    validate_save(c,row,row.linked)?;
    if row.manual_null || manual!=row.manual {
        c.execute("UPDATE account_transactions SET manual_values=?1,updated_at=?2 WHERE id=?3 AND user_id=?4",(manual.to_string(),now,row.id,owner))?;
    }
    Ok(())
}
/// AccountTransaction#transfer_candidates: at most two rows (two is an ambiguity) inside `from..=to`, the caller's 14 days.
pub(super) fn candidates(c:&Connection,owner:i64,row:&Row,from:chrono::DateTime<chrono::Utc>,to:chrono::DateTime<chrono::Utc>)->Result<Vec<i64>,WebError>{
    let withdrawal=row.kind==5;
    let mut statement=c.prepare("SELECT id FROM account_transactions t WHERE user_id=?1 AND base_currency=?2 AND entry_type=?3 AND transacted_at BETWEEN ?4 AND ?5 AND ((?3=4 AND base_amount<=?6 AND id NOT IN (SELECT linked_transaction_id FROM account_transactions WHERE user_id=?1 AND linked_transaction_id IS NOT NULL)) OR (?3=5 AND base_amount>=?6 AND linked_transaction_id IS NULL)) ORDER BY id LIMIT 2")?;
    let ids=statement.query_map((owner,&row.base,if withdrawal{4}else{5},codec::format_time(from),codec::format_time(to),row.amount.to_s_f()),|r|r.get::<_,i64>(0))?.collect::<Result<Vec<_>,_>>()?;
    Ok(ids)
}
/// The withdrawal's side of a link (update!): linked to `deposit` (no longer rejected), or unlinked and rejected so the
/// matcher never relinks it.
pub(super) fn set_link(c:&Connection,owner:i64,now:&str,withdrawal:i64,deposit:i64,link:bool)->Result<(),WebError>{
    let saving=Row::load(c,owner,withdrawal)?.ok_or_else(invalid)?;
    validate_save(c,&saving,link.then_some(deposit))?;
    c.execute("UPDATE account_transactions SET linked_transaction_id=?1,transfer_link_rejected=?2,updated_at=?3 WHERE id=?4 AND user_id=?5",(link.then_some(deposit),!link,now,withdrawal,owner))?;
    Ok(())
}
fn price(c:&Connection,ctx:&Ctx,owner:i64,now:&str,id:i64,params:&Value,fx:&super::fx::Prepared)->Result<Prepared,WebError>{
    let Some(row)=Row::load(c,owner,id)? else{return Ok(Prepared{response:super::layout::missing(),jobs:vec![]})};
    let raw=match params.get("price"){None|Some(Value::Null)=>String::new(),Some(Value::String(s))=>s.clone(),Some(Value::Number(n)) if n.is_f64()=>crate::web::format::float_to_s(n.as_f64().ok_or_else(invalid)?),Some(value)=>value.to_string()};
    let now_at=ctx.app.now().timestamp();
    let (held,shown)=(fx.denomination(c,owner,now_at)?,fx.shown(c,owner,now_at)?);
    let unit=unit(params);
    let usd=if raw.trim().is_empty(){None}else{
        let Some(value)=plain(&raw)else{return Ok(prepared(StatusCode::UNPROCESSABLE_ENTITY))};
        // The price is in the unit the form showed: dollars need no rate; another currency needs ITS rate held now, and a
        // form from before the unit field needs the display rate, as before. Otherwise nothing is stored.
        let rate=match unit {
            Some("USD")=>Some(Dec::one()),
            Some(unit)=>held.as_ref().filter(|d|d.currency==unit).map(|d|d.rate.clone()),
            None=>held.as_ref().map(|d|d.rate.clone()),
        };
        let Some(rate)=rate else {
            return Ok(Prepared{response:(StatusCode::UNPROCESSABLE_ENTITY,[(header::CONTENT_TYPE,turbo::CONTENT_TYPE)],redrawn(c,ctx,owner,&[id],&shown,unit,held.is_some())?).into_response(),jobs:vec![]});
        };
        let usd=number(value.div(&rate))?;
        // The service validates the converted plain decimal too (not only the input).
        let Some(usd)=plain(&usd.to_s_f())else{return Ok(prepared(StatusCode::UNPROCESSABLE_ENTITY))};
        // Venue-priced, waiting for our own price (D-PRICE-WAITING), or already priced (D-KNOWN-PRICE-READ-ONLY).
        if row::typed_price_refusal(c,&row,ctx.app.now().date_naive(),row::labels(c,owner)?.as_ref())?.is_some(){return Ok(prepared(StatusCode::UNPROCESSABLE_ENTITY))}
        Some(usd)
    };
    store_price(c,owner,now,&row,usd.map(|usd|usd.to_s_f()))?;
    let body=redrawn(c,ctx,owner,&[id],&shown,unit,held.is_some())?;
    Ok(Prepared{response:([(header::CONTENT_TYPE,turbo::CONTENT_TYPE)],body).into_response(),jobs:vec![(crate::tracker::jobs::TRACKER_LEDGER,owner.to_string())]})
}
fn transfer(c:&Connection,ctx:&Ctx,owner:i64,now:&str,id:i64,params:&Value,fx:&super::fx::Prepared)->Result<Prepared,WebError>{
    let Some(row)=Row::load(c,owner,id)?else{return Ok(Prepared{response:super::layout::missing(),jobs:vec![]})};
    let was_linked=row.linked();
    let pair=if was_linked {
        match (row.linked,row.inverse){(Some(deposit),_)=>Some((row.id,deposit)),(_,Some(withdrawal))=>Some((withdrawal,row.id)),_=>None}
    }else if matches!(row.kind,4|5){
        let withdrawal=row.kind==5;
        let edge=row.at.checked_add_signed(chrono::Duration::days(if withdrawal{14}else{-14})).ok_or_else(invalid)?;
        let (from,to)=if withdrawal{(row.at,edge)}else{(edge,row.at)};
        let candidates=candidates(c,owner,&row,from,to)?;
        if candidates.len()==1{Some(if withdrawal{(row.id,candidates[0])}else{(candidates[0],row.id)})}else{None}
    }else{None};
    let (ids,kind,message,jobs)=if let Some((withdrawal,deposit))=pair {
        set_link(c,owner,now,withdrawal,deposit,!was_linked)?;
        (vec![withdrawal,deposit],flash::NOTICE,if was_linked{"tracker.transfer_unlinked"}else{"tracker.transfer_linked"},vec![(crate::tracker::jobs::PORTFOLIO_BACKFILL,owner.to_string()),(crate::tracker::jobs::TRACKER_LEDGER,owner.to_string())])
    }else{(vec![id],flash::ALERT,"tracker.transfer_no_candidate",vec![])};
    let now_at=ctx.app.now().timestamp();
    let (held,shown)=(fx.denomination(c,owner,now_at)?,fx.shown(c,owner,now_at)?);
    let mut body=redrawn(c,ctx,owner,&ids,&shown,unit(params),held.is_some())?;
    // The foundation flash template has insignificant boundary whitespace; this route
    // also pins 2.x's unnormalised bytes, including the blank line after the icon.
    let messages=flash::render(&flash::take(&ctx.session,&[(kind,ctx.t(message))]))?;
    let messages=messages.trim_matches('\n').replace("</svg>\n</button>","</svg>\n\n</button>");
    body.push_str(&turbo::prepend_flash(&messages));
    Ok(Prepared{response:([(header::CONTENT_TYPE,turbo::CONTENT_TYPE)],body).into_response(),jobs})
}
async fn mutate(app:App,ctx:Ctx,id:String,is_price:bool,headers:HeaderMap)->Result<Response,WebError>{
    let Some(owner)=ctx.user().map(|u|u.id)else{return Ok(auth::unauthenticated(&ctx))};
    let params=match ActionParams::parse_v2(&ctx.params){Ok(p)=>p,Err(e)=>return Ok(e.status().into_response())};
    let Some(id)=crate::web::bot::id_from_path(&id) else{return Ok(super::layout::missing())};
    // Resolve ownership before doing any network work. The writer loads the row again.
    if !app.db(move|c|Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM account_transactions WHERE id=?1 AND user_id=?2)",(id,owner),|r|r.get::<_,bool>(0))?)).await? {return Ok(super::layout::missing());}
    let fx=super::fx::prepare(&app,owner).await?;
    drop(headers);
    app.db(move|c|budget::within(||write(c,&ctx,owner,|c,owner,now|if is_price{price(c,&ctx,owner,now,id,params.value(),&fx)}else{transfer(c,&ctx,owner,now,id,params.value(),&fx)}))).await

}
pub async fn update_price(State(app):State<App>,Extension(ctx):Extension<Ctx>,Path(id):Path<String>,headers:HeaderMap)->Result<Response,WebError>{mutate(app,ctx,id,true,headers).await}
pub async fn toggle_transfer(State(app):State<App>,Extension(ctx):Extension<Ctx>,Path(id):Path<String>,headers:HeaderMap)->Result<Response,WebError>{mutate(app,ctx,id,false,headers).await}
