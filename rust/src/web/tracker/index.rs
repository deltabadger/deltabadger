//! TrackerController#index: the early views, the first-sync and cold pages, and the populated page.
use super::{auth,layout,Ctx,App,WebError};
use crate::web::shell::{self,Shell};
use axum::{extract::{Extension,State},http::StatusCode,response::Response};
use askama::Template;
use rusqlite::Connection;

#[derive(Template)]
#[template(path="tracker/early.html")]
struct Early<'a>{v:&'a Ctx,preferences:String,tax_report:String,sync:String,missing:bool,connect:String,pending:String}

fn render(c:&Connection,ctx:&Ctx,owner:i64,fx:&super::fx::Prepared)->Result<Response,WebError>{
    // D-TRACKER-NO-PROVIDER-WALL (Rust only, PLAN-venue-prices S3): no market-data provider no longer keeps an account
    // from its tracker; the venues price what they can and the page's banner names the rest.
    let missing=false;
    {
        // 2.x's order: the venue (`Exchange.find`, 404) before any date is read; #710 slice 5: or the account.
        if let Err(missing)=super::scope::read(c,ctx,owner)? {return Ok(missing);}
        if let Some(answer)=super::window::structured_exchange(c,ctx)? {return Ok(answer);}
        // `filtered_transactions` reads the window on every page past the market-data check (PLAN-A19).
        if super::window::read(ctx,super::window::zone(ctx)).is_err() {return Ok(layout::bad_request());}
        let keyed:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM api_keys WHERE user_id=?1) OR EXISTS(SELECT 1 FROM account_transactions WHERE user_id=?1)",[owner],|r|r.get(0))?;
        // #710 7a §4: one presence rule with the account list: an account 2+ something still names (a balance, a snapshot, …)
        // is the user's too, shown broken without a key.
        let kept=crate::identity::kept(c,owner)?;
        let mut keyless=false;
        for (_,id) in &kept {keyless|=!c.query_row("SELECT EXISTS(SELECT 1 FROM exchange_account_keys WHERE account_id=?1)",[id],|r|r.get::<_,bool>(0))?;}
        let populated=keyed||!kept.is_empty();
        let settings:Option<String>=c.query_row("SELECT tracker_settings FROM users WHERE id=?1",[owner],|r|r.get(0))?;
        let settings:serde_json::Value=match settings {Some(text)=>serde_json::from_str(&text).map_err(|_|super::row::invalid())?,None=>serde_json::Value::Null};
        let pending=settings.get("pending_report").is_some_and(serde_json::Value::is_object);
        if populated {
            // The first-sync and cold first-day pages state their own never-a-number reasons; a pending report is
            // read by the full page only.
            // The first-sync and cold pages show keyed venues only: a kept account without a key is on the full page.
            if !pending && !keyless && super::first_sync::supported(c,owner)? {return super::first_sync::render(c,ctx,owner);}
            if !pending && !keyless && super::holdings::supported(c,owner)? {
                let cold=super::holdings::prepare(c,ctx,owner,fx)?;return super::first_sync::render_with(c,ctx,owner,Some(cold));
            }
            return super::populated::page(c,ctx,owner,fx);
        }
    }
    let Some(user)=ctx.user() else{return Ok(auth::unauthenticated(ctx))};
    let pending={
        let settings:Option<String>=c.query_row("SELECT tracker_settings FROM users WHERE id=?1",[owner],|r|r.get(0))?;
        let settings:serde_json::Value=match settings {Some(text)=>serde_json::from_str(&text).map_err(|_|super::row::invalid())?,None=>serde_json::Value::Null};
        super::populated::pending_report(c,ctx,owner,&settings)?
    };
    let connect=ctx.t("button.connect");
    let body=Early{v:ctx,preferences:format!("user_{owner}:preferences"),tax_report:format!("user_{owner}:tax_report"),sync:format!("user_{owner}:sync"),missing,connect,pending}.render()?;
    let page=layout::Page{status:StatusCode::OK,body,flash_now:vec![]};
    if ctx.turbo_frame.is_some() {return layout::frame(&ctx.csrf_token(),&page);}
    let shell=Shell::load(c,&ctx.app,user)?;
    shell::application_with_flash_extra(ctx,&ctx.csrf_token(),user,&shell,page,"  <div id=\"sync-warnings\" data-turbo-permanent>\n    \n  </div>\n")
}

/// `load_ledgers` and `load_history`: the jobs this page asks for, past the market-data check, for any account (2.x
/// runs both loaders whether or not anything is connected). The ledger walks while `Ledger.cached` is nil, its inputs
/// moved, or it failed (an import under way or not complete leaves it as published). The sweep is asked for by its own gate, `backfill::wanted`, which covers the page's test for every scope;
/// unlike `stale_prices?` it ignores a partial row outside the window (today's, the sync's to rewrite), which no sweep
/// writes. A gate that cannot be read drops its own wake only.
fn wakes(c:&Connection,ctx:&Ctx,owner:i64)->Result<Vec<(&'static str,String)>,WebError>{
    use crate::tracker::{backfill,cache,jobs};
    let now=ctx.app.now();
    let mut out=vec![];
    if !matches!(crate::figures::budget::within(||cache::read(c,owner,None,now)),Ok(cache::State::Warm(_))) {out.push((jobs::TRACKER_LEDGER,owner.to_string()));}
    // Not a sweep CoinGecko throttled in the last day (its 429 marker, dated): its next scheduled run asks again. Waking it
    // from every page would walk, publish and refresh the page, which asks again, with no price to be had. A marker older
    // than a day (or undated) no longer holds the page back: no scheduled run may be left to clear it.
    let throttled=crate::app_config::get_plain(c,&backfill::rate_limited_key(owner)).map_err(WebError::Config)?
        .and_then(|at|at.parse::<chrono::DateTime<chrono::Utc>>().ok()).is_some_and(|at|now-at<chrono::Duration::days(1));
    match crate::figures::budget::within(||backfill::wanted(c,&ctx.app.cipher,owner,now.date_naive())) {
        Ok(true) if throttled=>{}
        Ok(true)=>out.push((jobs::PORTFOLIO_BACKFILL,owner.to_string())),
        Ok(false)=>{}
        Err(e)=>crate::engine::log(&format!("[tracker] backfill check for user {owner} failed: {e:?}")),
    }
    Ok(out)
}

pub async fn index(State(app):State<App>,Extension(ctx):Extension<Ctx>)->Result<Response,WebError>{
    let Some(owner)=ctx.user().map(|u|u.id)else{return Ok(auth::unauthenticated(&ctx))};
    // The display currency's rate as held: a page never fetches it (`fx::held`). Only a page served asks for jobs.
    let (page,wanted)=app.db(move|c|super::read::only(c,|c|{
        let fx=super::fx::held(&ctx.app,c,owner)?;
        let page=render(c,&ctx,owner,&fx)?;
        let wanted=if page.status()==StatusCode::OK {wakes(c,&ctx,owner)?} else {vec![]};
        Ok((page,wanted))
    })).await?;
    for (name,scope) in wanted {app.wake_job(name,&scope);}
    Ok(page)
}
