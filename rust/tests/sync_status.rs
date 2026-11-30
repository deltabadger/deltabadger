//! The import toast (web::sync_status, Jan 11-29): whenever an account's history import is under way, whoever started it,
//! and whatever the page did meanwhile. Derived from the jobs' stored state and what the runner holds.
mod common;
use chrono::{DateTime, Duration, Utc};
use deltabadger::jobs::state;
use deltabadger::sync::cache::importing;

fn at(minutes: i64) -> DateTime<Utc> { "2026-11-29T22:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::minutes(minutes) }

#[test]
fn an_import_shows_while_it_runs_is_asked_for_or_waits_for_its_walk() {
    let (_dir, o, s) = common::install_alpaca();
    let (c, owner, key) = (&o.primary, s.user_id, s.api_key_id.to_string());
    let count = |busy: &dyn Fn(&str, &str) -> bool| importing(c, owner, busy).unwrap().len();
    let idle = |_: &str, _: &str| false;
    let asked = |job: &str, scope: &str| job == "ledger_sync" && scope == key;
    let walking = |job: &str, scope: &str| job == "tracker_ledger" && scope == owner.to_string();
    assert_eq!(count(&idle), 0, "nothing under way");
    assert_eq!(count(&asked), 1, "a wake queued or a run in hand (a bot's order, the schedule, the button)");
    state::mark_incomplete(c, "ledger_sync", Some(&key), at(0)).unwrap();
    assert_eq!(count(&idle), 1, "an import left incomplete (a restart mid-run) still shows");
    state::record_error(c, "ledger_sync", Some(&key), at(1), "venue down").unwrap();
    assert_eq!(count(&idle), 0, "a failed import is the tracker's 'stopped' notice, not a spinner");
    assert_eq!(count(&asked), 1, "its retry, in hand, shows again");
    state::record_success(c, "ledger_sync", Some(&key), at(2)).unwrap();
    assert_eq!(count(&idle), 0);
    assert_eq!(count(&walking), 1, "landed since the last walk, and the walk to come: the numbers are not shown yet");
    state::record_success(c, "tracker_ledger", Some(&owner.to_string()), at(3)).unwrap();
    assert_eq!(count(&walking), 0, "a walk for another reason (a cold page) is no import");
}

#[test]
fn the_messages_are_the_toast_its_success_or_its_plain_end() {
    use deltabadger::web::sync_status::message;
    let shown = message("en", &["Alpaca".into(), "Binance 2".into()], false);
    assert!(shown.starts_with(r#"<turbo-stream action="append" target="flash"><template><div id="sync-progress" class="flash__message salert salert--syncing" data-done="#), "{shown}");
    assert!(shown.contains("Alpaca, Binance 2"), "{shown}");
    assert_eq!(message("en", &[], true), r#"<turbo-stream action="remove" target="sync-progress" data-done></turbo-stream>"#);
    assert_eq!(message("en", &[], false), r#"<turbo-stream action="remove" target="sync-progress"></turbo-stream>"#);
}

#[test]
fn the_runner_reports_wakes_and_watched_slots() {
    let wakers = deltabadger::jobs::Wakers::default();
    let heard = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let into = heard.clone();
    wakers.on_change(move |job, scope| into.lock().unwrap().push((job.to_string(), scope.map(str::to_string))));
    wakers.wake("ledger_sync", Some("7"), None);
    wakers.wake("balance_sync", Some("7"), None);
    wakers.wake("tracker_ledger", Some("1"), None);
    assert_eq!(*heard.lock().unwrap(), [("ledger_sync".to_string(), Some("7".to_string())), ("tracker_ledger".to_string(), Some("1".to_string()))],
               "only the import and the walk after it");
}
