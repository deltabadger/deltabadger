//! Bots::CancelOrdersController#destroy: cancel one open order from the bot page, inside the request, as 2.x does
//! (PLAN-A4-cancel r4). The one exception to "no venue call in a request": ONE bounded, idempotent venue call for an
//! action whose answer the user is waiting for, and the request never writes order state. It sends the cancel, leaves the
//! engine a re-read (`REREAD`) and wakes it; the engine's follow-up poll settles the row.
use super::page;
use crate::web::{auth, flash, i18n, layout::{self, Ctx}, turbo, App, WebError};
use crate::venue::{Venue, VenueError, VenueFactory};
use rusqlite::OptionalExtension;
use axum::{extract::{Extension, Path, State}, http::StatusCode, response::{IntoResponse, Response}};

/// Rust-only: `rust_cancel_reread:{transaction id}` → `{"bot": id}`, a user cancel's re-read the engine owes
/// (engine::run::run_cancel_rereads). Never order state.
pub const REREAD: &str = "rust_cancel_reread:";

enum Found { NoBot, NoRow, Refused, Answered { cancelled: bool, invalid_key: Option<String> } }

/// What one bounded cancel came to: the venue's yes, its refusal (with whether its text is the venue's invalid-key error),
/// or no answer at all (a transport failure or the timeout, with its message).
pub(crate) enum Sent { Cancelled, Refused { errors: Vec<String>, invalid_key: bool }, Unanswered(String) }
/// #710 7a §9.1: the refusal of a cancel through a key whose identity read names another account.
const FENCED: &str = crate::venue::FENCED;
/// The cancel's yes, read after the key was found to open another account: not confirmed.
const UNCONFIRMED: &str = "the cancel could not be confirmed: the API key was found to open another account while it was sent";
impl Sent {
    /// Whether the cancel reached the venue, or may have: a fenced refusal sent nothing, so there is nothing to re-read.
    fn reached(&self) -> bool { !matches!(self, Sent::Refused { errors, .. } if errors.len() == 1 && errors[0] == FENCED) }
}

/// The one cancel operation (with the adapter's own steps), bounded, never retried here. No transaction is open.
/// `account` is the account the order is cancelled on: its key is checked for the fence right before the send, after
/// every earlier await (a KuCoin account-mode lookup), so an order id of A never goes through a key found to open B.
pub(crate) fn send<V: Venue>(c: &rusqlite::Connection, runtime: &tokio::runtime::Handle, venue: &V, order: &crate::venue::OrderRef,
                             account: crate::identity::Account) -> Result<Sent, WebError> {
    if crate::engine::model::key_fenced(c, &crate::engine::model::Bot::key_holder(account))? {
        return Ok(Sent::Refused { errors: vec![FENCED.into()], invalid_key: true });
    }
    Ok(match runtime.block_on(tokio::time::timeout(crate::venue::http::TOTAL_TIMEOUT, venue.cancel_with(order))) {
        // #710 7a rule R1: a yes read once the key was found to open another account (while the cancel was out) confirms
        // nothing for this account.
        Ok(Ok(())) if crate::engine::model::key_fenced(c, &crate::engine::model::Bot::key_holder(account))? => Sent::Unanswered(UNCONFIRMED.into()),
        Ok(Ok(())) => Sent::Cancelled,
        Ok(Err(VenueError::Rejected(errors) | VenueError::Unauthorized(errors) | VenueError::Coded { errors, .. })) => {
            let invalid_key = venue.rules().is_invalid_key(&errors);
            Sent::Refused { errors, invalid_key }
        }
        // D-CANCEL-TRANSPORT-FAILURE: 2.x's controller does not rescue a network failure (a 500); here it is a failure.
        Ok(Err(VenueError::Transient(why) | VenueError::Ambiguous(why))) => Sent::Unanswered(why),
        Err(_) => Sent::Unanswered(format!("the exchange did not answer within {} seconds", crate::venue::http::TOTAL_TIMEOUT.as_secs())),
    })
}

/// D-CANCEL-REREAD-ALWAYS: whatever the answer, the row is re-read (a refusal may hide a cancel that landed); 2.x re-reads
/// after a success only. The re-read is the engine's; this is the request's only write. One IMMEDIATE transaction: two
/// overlapping cancels of the row must not both try the insert. A cancel that sent nothing (a fenced key) leaves none.
pub(crate) fn reread(c: &rusqlite::Connection, app: &App, bot: i64, tx: i64, sent: &Sent) -> Result<(), WebError> {
    if !sent.reached() { return Ok(()) }
    crate::engine::model::locked(c, |c| crate::app_config::set_plain(c, &format!("{REREAD}{tx}"), &serde_json::json!({ "bot": bot }).to_string(), app.now())
        .map_err(crate::engine::EngineError::Data))?;
    app.wake_engine();
    Ok(())
}

/// Cancel row `tx` (order `external`) of `bot` on the bot's own venue, as Transaction#cancel does (`bot.cancel_order`),
/// and leave the engine its re-read. The bot page and BotApi::Orders::Cancel's DB-id path both come here.
pub(crate) fn send_for_row<F: VenueFactory>(c: &rusqlite::Connection, app: &App, factory: &F, runtime: &tokio::runtime::Handle,
    bot: &crate::engine::model::Bot, tx: i64, external: &str) -> Result<Sent, WebError> {
    let order = crate::venue::OrderRef::load(c, tx, external)?;
    // #710: on the account the order was placed on, which the bot may have left since: never another account's order of
    // the same venue id.
    let Some(account) = crate::identity::Account::of_order(c, tx)? else { return Ok(Sent::Unanswered("the order's account is another user's or exchange's".into())) };
    // #710 7a §9.1: a key whose identity read names another account cancels nothing there (`send`): the order waits for a
    // key that reads its account. Nothing is sent, nothing re-read.
    // Every credential, proxy and account rule is the engine's: the venue is built as the engine builds it, from the order's
    // account's key, never the bot's (a move may land between two reads). IBKR's venue on the bot's own account is the bot's
    // binding (no move of an IBKR bot leaves its orders on another account).
    let ibkr = crate::engine::model::exchange_type(c, bot)? == crate::venue::ibkr::IBKR;
    let sent = if ibkr && crate::identity::Account::of_bot(c, bot.id)? == Some(account) {
        send(c, runtime, &crate::engine::run::venue_for(c, factory, &app.cipher, bot)?.0, &order, account)?
    } else {
        send(c, runtime, &crate::engine::run::venue_for_key(c, factory, &app.cipher, account)?, &order, account)?
    };
    reread(c, app, bot.id, tx, &sent)?;
    Ok(sent)
}

/// The production venues a request cancels on: the engine's factory, on the App's Alpaca hosts and, where a test set one,
/// its KuCoin host (the web's key-check URL).
pub(crate) fn live_factory(c: &rusqlite::Connection, app: &App) -> crate::venue::alpaca::LiveFactory {
    let factory = crate::venue::alpaca::LiveFactory::for_install(c, &app.cipher).with_clock(app.clock.clone()).on_hosts(app.settings_key_hosts.clone());
    match app.venue_key_url_set(crate::venue::kucoin::KUCOIN) { Some(base) => factory.with_kucoin_base(&base), None => factory }
}

/// `work` on a connection of its own in a blocking task, so the web's shared connection is never held while a venue
/// answers (as the rebalance Resume). `work` gets the runtime to block on.
pub(crate) async fn on_own_connection<T: Send + 'static>(app: &App, work: impl FnOnce(&rusqlite::Connection, &App, &tokio::runtime::Handle) -> Result<T, WebError> + Send + 'static) -> Result<T, WebError> {
    let path = app.db(|c| c.path().filter(|path| !path.is_empty()).map(str::to_owned)
        .ok_or_else(|| WebError::Config("a cancel requires an install database".into()))).await?;
    let inner = app.clone();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || -> Result<T, WebError> {
        let connection = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        crate::store::configure(&connection)?;
        work(&connection, &inner, &runtime)
    }).await.map_err(|e| WebError::Task(e.to_string()))?
}

pub async fn destroy(State(app): State<App>, Extension(ctx): Extension<Ctx>, Path((bot, tx)): Path<(String, String)>) -> Result<Response, WebError> {
    destroy_with_factory(State(app), Extension(ctx), Path((bot, tx)), live_factory).await
}

/// The handler with an injected venue factory, for deterministic transport tests.
#[doc(hidden)]
pub async fn destroy_with_factory<F: VenueFactory>(State(app): State<App>, Extension(ctx): Extension<Ctx>, Path((bot, tx)): Path<(String, String)>,
    factory: impl FnOnce(&rusqlite::Connection, &App) -> F + Send + 'static) -> Result<Response, WebError> {
    let Some(user) = ctx.user().cloned() else { return Ok(auth::unauthenticated(&ctx)) };
    let found = on_own_connection(&app, move |c, inner, runtime| -> Result<Found, WebError> {
        // 2.x's before_actions, in order: Botable#set_bot, set_transaction; then Transaction#cancel.
        let Some(id) = super::id_from_path(&bot) else { return Ok(Found::NoBot) };
        let status: Option<i64> = c.query_row("SELECT status FROM bots WHERE id = ?1 AND user_id = ?2", (id, user.id), |r| r.get(0)).optional()?;
        if status.is_none_or(|s| s == crate::enums::BotStatus::Deleted as i64) { return Ok(Found::NoBot) }
        let tx = tx.strip_suffix(".turbo_stream").unwrap_or(&tx);
        let row: Option<(i64, Option<String>)> = match super::id_from_path(tx) {
            Some(tx) => c.query_row(&format!("SELECT id, {} FROM transactions WHERE id = ?1 AND bot_id = ?2", crate::venue_ids::order_id(c, "transactions")?), (tx, id), |r| Ok((r.get(0)?, r.get(1)?))).optional()?,
            None => None,
        };
        let Some((tx, external)) = row else { return Ok(Found::NoRow) };
        // Transaction#cancel refuses an imported row; a row with no order id has nothing to name (D-CANCEL-NO-EXTERNAL-ID).
        let Some(ext) = external.filter(|e| !e.starts_with("imported_")) else { return Ok(Found::Refused) };
        let bot = crate::engine::model::load_bot(c, id)?;
        let name: String = crate::identity::with_bot_account("b", |account| c.query_row(&format!("SELECT coalesce({}, '') FROM bots b LEFT JOIN exchanges e ON e.id = b.exchange_id WHERE b.id = ?1", crate::identity::plain_label_sql("e.name", account)), [id], |r| r.get(0)))?;
        let factory = factory(c, inner);
        Ok(match send_for_row(c, inner, &factory, runtime, &bot, tx, &ext)? {
            Sent::Cancelled => Found::Answered { cancelled: true, invalid_key: None },
            Sent::Refused { invalid_key, .. } => Found::Answered { cancelled: false, invalid_key: invalid_key.then_some(name) },
            Sent::Unanswered(_) => Found::Answered { cancelled: false, invalid_key: None },
        })
    }).await;
    match found {
        Ok(Found::NoBot) => Ok(page::not_found(&ctx)),
        Ok(Found::NoRow) => Ok(layout::missing()),
        Ok(Found::Refused) => answer(&ctx, false, None),
        Ok(Found::Answered { cancelled, invalid_key }) => answer(&ctx, cancelled, invalid_key.as_deref()),
        Err(e) => layout::or_refused(&ctx, e),
    }
}

/// 2.x's `render turbo_stream: turbo_stream_prepend_flash` with flash.now: notice on success, else alert (422).
fn answer(ctx: &Ctx, cancelled: bool, invalid_key: Option<&str>) -> Result<Response, WebError> {
    let (style, text) = match (cancelled, invalid_key) {
        (true, _) => ("primary", i18n::text(ctx.locale, "bot.messages.order_cancelled", &[])),
        (false, Some(exchange)) => ("danger", i18n::text(ctx.locale, "bot.messages.failed_to_cancel_order_invalid_api_key", &[("exchange_name", i18n::Arg::Text(exchange))])),
        (false, None) => ("danger", i18n::text(ctx.locale, "bot.messages.failed_to_cancel_order", &[])),
    };
    let body = turbo::prepend_flash(flash::render(&[flash::Message { style, text }])?.trim_end());
    Ok((if cancelled { StatusCode::OK } else { StatusCode::UNPROCESSABLE_ENTITY }, [(axum::http::header::CONTENT_TYPE, turbo::CONTENT_TYPE)], body).into_response())
}
