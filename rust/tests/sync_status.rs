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
    use deltabadger::web::sync_status::{message, Toast};
    let shown = message("en", &Toast::Import(vec!["Alpaca".into(), "Binance 2".into()]), false);
    assert!(shown.starts_with(r#"<turbo-stream action="append" target="flash"><template><div id="sync-progress" class="flash__message salert salert--syncing" data-done="#), "{shown}");
    assert!(shown.contains("Alpaca, Binance 2"), "{shown}");
    assert_eq!(message("en", &Toast::Idle, true), r#"<turbo-stream action="remove" target="sync-progress" data-done></turbo-stream>"#);
    assert_eq!(message("en", &Toast::Idle, false), r#"<turbo-stream action="remove" target="sync-progress"></turbo-stream>"#);
}

/// Plan chart-wait §4: with no import under way, the tracker's walk or history sweep shows the same toast, "Updating your
/// portfolio…" (no success text); an import wins over it.
#[test]
fn the_tracker_updating_is_the_same_toast_and_an_import_wins() {
    use deltabadger::web::sync_status::{message, read, Toast};
    let (_dir, o, s) = common::install_alpaca();
    let (c, owner, key) = (&o.primary, s.user_id, s.api_key_id.to_string());
    let me = owner.to_string();
    let toast = |busy: &dyn Fn(&str, &str) -> bool| read(c, owner, busy).unwrap().1;
    assert_eq!(toast(&|_, _| false), Toast::Idle);
    for job in ["tracker_ledger", "portfolio_backfill"] {
        assert_eq!(toast(&|j, scope| j == job && scope == me), Toast::Updating, "{job}");
    }
    let shown = message("en", &Toast::Updating, false);
    assert_eq!(shown, "<turbo-stream action=\"append\" target=\"flash\"><template><div id=\"sync-progress\" class=\"flash__message salert salert--syncing\">\n    Updating your portfolio…\n  </div></template></turbo-stream>");
    let both = |j: &str, scope: &str| (j == "ledger_sync" && scope == key) || (j == "portfolio_backfill" && scope == me);
    assert!(matches!(toast(&both), Toast::Import(labels) if labels.len() == 1), "an import wins");
}

/// The moves between states: an import that ends with its walk's publication sends its success, and records Idle even
/// when the tracker is still updating (the next change shows that), so the success is never replaced; an import that
/// ends otherwise turns into the updating toast; the updating toast ends with a plain remove.
#[test]
fn the_states_move_without_replacing_a_success() {
    use deltabadger::web::sync_status::{message, transition, Toast};
    let import = Toast::Import(vec!["Alpaca".into()]);
    let success = r#"<turbo-stream action="remove" target="sync-progress" data-done></turbo-stream>"#.to_string();
    let plain = r#"<turbo-stream action="remove" target="sync-progress"></turbo-stream>"#.to_string();
    assert_eq!(transition("en", &import, Toast::Updating, true, false), (Toast::Idle, success.clone()), "a backfill queued behind a successful import");
    assert_eq!(transition("en", &import, Toast::Idle, true, false), (Toast::Idle, success));
    assert_eq!(transition("en", &import, Toast::Updating, false, false), (Toast::Updating, message("en", &Toast::Updating, false)), "no publication: replaced");
    assert_eq!(transition("en", &import, Toast::Updating, true, true), (Toast::Updating, message("en", &Toast::Updating, false)), "an import stopped");
    assert_eq!(transition("en", &Toast::Updating, Toast::Idle, true, false), (Toast::Idle, plain.clone()), "the updating toast never says imported");
    assert_eq!(transition("en", &Toast::Idle, Toast::Updating, false, false), (Toast::Updating, message("en", &Toast::Updating, false)));
    assert_eq!(transition("en", &Toast::Updating, import.clone(), false, false), (import.clone(), message("en", &import, false)));
}

/// flash_stack_controller.js: a success held for its refresh releases `#sync-progress` first, so the updating toast that
/// follows (appended under that id) is a new toast, never the held success; each held success has its own end, so a
/// second never drops the first (Codex r4, r5).
#[test]
fn a_held_success_releases_its_id_and_keeps_its_own_end() {
    let js = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/web/javascript/controllers/flash_stack_controller.js")).unwrap();
    // The held branch: right after the early end (no refresh to wait for), its first statement releases the id, before
    // it waits; then the wait joins the set.
    let early = "shown >= refreshing) return end()";
    let held = &js[js.find(early).expect("the early end") + early.len()..];
    let code: Vec<&str> = held[..held.find("pending.add(wait)").expect("each held success is added to the set")].lines()
        .map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("//")).collect();
    assert_eq!(code.first(), Some(&"t.removeAttribute(\"id\")"), "its id released first: {code:?}");
    assert!(code.iter().any(|l| l.starts_with("const wait = () =>")), "{code:?}");
    // The node is the one under the id when the remove renders (an append in the same frame may have replaced it).
    let render = js.find("e.detail.render = (element) => {").expect("render wrapped");
    assert!(js[render..].trim_start_matches("e.detail.render = (element) => {").trim_start().lines().find(|l| !l.trim().is_empty() && !l.trim().starts_with("//"))
                .is_some_and(|l| l.trim() == "const t = document.getElementById(stream.getAttribute(\"target\"))"), "looked up at render time");
    assert!(js.contains("const pending = new Set()") && !js.contains("pending = ()") && !js.contains("pending = null"), "no single shared end");
    assert!(js.contains("pending.delete(wait)") && js.contains("ends.forEach((end) => end())"), "every held success ends");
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
