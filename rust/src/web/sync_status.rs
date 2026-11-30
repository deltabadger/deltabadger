//! The import toast (Jan, 11-29: "Sync = toast visible, no matter who started it, or if the page was refreshed"). It is
//! derived, never stored: the accounts whose history import is under way (`sync::cache::importing`, from the jobs' stored
//! state and what the runner holds), sent on `user_<owner>:sync_status`, which every signed-in page subscribes to (the
//! layout). It is the only writer of `#sync-progress`. A page that subscribes is sent the state then; every change the
//! runner reports (`Wakers::on_change`) sends the new state to all of the owner's pages when it differs from the last
//! one sent. One lock orders both, so the last message a page gets is the latest state.
use super::{i18n, App};
use rusqlite::{Connection, OptionalExtension};
use std::collections::BTreeMap;

pub fn stream(owner: i64) -> String { format!("user_{owner}:sync_status") }

/// The labels last sent to each owner's pages (none: no toast). Held across computing and sending.
static SENT: tokio::sync::Mutex<BTreeMap<i64, Vec<String>>> = tokio::sync::Mutex::const_new(BTreeMap::new());

/// Whether the runner holds, has woken or is asked for `job` in `scope`.
fn busy(app: &App) -> impl Fn(&str, &str) -> bool + Send + 'static {
    let (listing, pending) = app.job_wakers().map(|w| (w.listing(), w.pending())).unwrap_or_default();
    move |job, scope| listing.iter().any(|l| l.name == job && l.scope.as_deref() == Some(scope) && (l.running || l.woken))
        || pending.iter().any(|(j, s)| j == job && s.as_deref() == Some(scope))
}

/// The owner's locale and the labels of the accounts importing, each once.
/// The owner's locale, the labels of the accounts importing (each once), and whether an account's import stopped (then
/// an end is no success).
fn read(c: &Connection, owner: i64, busy: &dyn Fn(&str, &str) -> bool) -> Result<(&'static str, Vec<String>, bool), String> {
    let stored: Option<String> = c.query_row("SELECT locale FROM users WHERE id = ?1", [owner], |r| r.get(0)).optional().map_err(|e| e.to_string())?.flatten();
    let locale = crate::mail::render::user_locale(stored.as_deref());
    let mut labels: Vec<String> = vec![];
    for a in crate::sync::cache::importing(c, owner, busy).map_err(|e| format!("{e:?}"))? {
        let name: Option<String> = c.query_row("SELECT name FROM exchanges WHERE id = ?1", [a.exchange_id], |r| r.get(0)).optional().map_err(|e| e.to_string())?.flatten();
        let label = crate::identity::label_or(c, (a.id > 0).then_some(a.id), &name.unwrap_or_default()).map_err(|e| e.to_string())?.plain();
        if !labels.contains(&label) { labels.push(label); }
    }
    let stopped = !crate::sync::cache::stopped(c, owner).map_err(|e| format!("{e:?}"))?.is_empty();
    Ok((locale, labels, stopped))
}

/// The message for `labels`: the toast (Turbo's append replaces a child of `#flash` with its id), or its end: with the
/// success text when the tracker walk that ends it published new numbers (flash_stack_controller.js waits for the
/// refresh sent before it), else a plain remove.
pub fn message(locale: &str, labels: &[String], success: bool) -> String {
    if labels.is_empty() {
        let done = if success { " data-done" } else { "" };
        return format!("<turbo-stream action=\"remove\" target=\"sync-progress\"{done}></turbo-stream>");
    }
    let exchange = [("exchange", i18n::Arg::Text(&labels.join(", ")))];
    let text = i18n::t(locale, "tracker.importing_from", &exchange);
    let done = i18n::t(locale, "tracker.imported_from", &exchange);
    super::turbo::stream("append", "flash", &format!("<div id=\"sync-progress\" class=\"flash__message salert salert--syncing\" data-done=\"{done}\">\n    {text}\n  </div>"))
}

async fn current(app: &App, owner: i64) -> Option<(&'static str, Vec<String>, bool)> {
    let busy = busy(app);
    let read = app.db(move |c| Ok(read(c, owner, &busy))).await.map_err(|e| format!("{e:?}")).and_then(|r| r);
    read.map_err(|e| crate::engine::log(&format!("[sync] import status of user {owner} unread: {e}"))).ok()
}

/// Something about `owner`'s imports changed: the state, to all their pages, when it is not what was sent last.
pub async fn changed(app: &App, owner: i64) {
    let mut sent = SENT.lock().await;
    let Some((locale, labels, stopped)) = current(app, owner).await else { return };
    let before = sent.get(&owner).cloned().unwrap_or_default();
    if labels == before { return; }
    // An import that starts forgets an earlier walk's publication: only its own walk's says "imported", and not when an
    // account's import stopped meanwhile.
    let success = crate::jobs::notifications::take_published(owner) && labels.is_empty() && !stopped;
    if labels.is_empty() { sent.remove(&owner); } else { sent.insert(owner, labels.clone()); }
    app.hub.broadcast(&stream(owner), &message(locale, &labels, success));
}

/// A page of `owner`'s subscribed: the state now, to it alone (never a success: it saw no refresh), under the lock.
pub async fn subscribed(app: &App, owner: i64, post: impl FnOnce(&str)) {
    let mut sent = SENT.lock().await;
    let Some((locale, labels, _)) = current(app, owner).await else { return };
    // A toast shown here is one its end must reach: it counts as sent.
    if !labels.is_empty() { sent.insert(owner, labels.clone()); }
    post(&message(locale, &labels, false));
}

/// The runner's report of a watched job (`Wakers::on_change`): its owner's state, sent from a task of its own.
pub fn watch(app: &App, job: &str, scope: Option<&str>) {
    let (Some(scope), Ok(runtime)) = (scope.and_then(|s| s.parse::<i64>().ok()), tokio::runtime::Handle::try_current()) else { return };
    // Only a served app follows the runner (a router test's app is built further after its jobs attach).
    if !app.job_wakers().is_ok_and(|w| w.watching()) { return; }
    let (app, ledger) = (app.clone(), job == crate::sync::jobs::LEDGER_SYNC);
    runtime.spawn(async move {
        let owner = if !ledger { Some(scope) } else {
            app.db(move |c| Ok(c.query_row("SELECT user_id FROM api_keys WHERE id = ?1", [scope], |r| r.get::<_, i64>(0)).optional()?)).await.ok().flatten()
        };
        if let Some(owner) = owner { changed(&app, owner).await; }
    });
}

/// `owner`'s state, sent from a task of its own (a key deleted: no job of its is left to report it).
pub fn soon(app: &App, owner: i64) { watch(app, crate::tracker::jobs::TRACKER_LEDGER, Some(&owner.to_string())); }
