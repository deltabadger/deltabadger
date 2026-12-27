//! copies: an account with no key that only repeats another one is joined to it (its copies deleted, it tombstoned);
//! anything of its own, or any record the two disagree on, keeps it.
mod common;
use common::seed;
use common::two_accounts::{blocked, fresh, now_text, run_copies, Two};
use deltabadger::jobs::Outcome;
use deltabadger::copies::{self, Kept};
use deltabadger::store::{self, Paths};
use rusqlite::{params, Connection};

fn install() -> (tempfile::TempDir, store::Opened) {
    let dir = common::baseline_install();
    let o = store::open(&Paths::from_env(&|_| None, dir.path())).unwrap();
    (dir, o)
}
fn one<T: rusqlite::types::FromSql>(c: &Connection, sql: &str) -> T { c.query_row(sql, [], |r| r.get(0)).unwrap() }
fn now() -> chrono::DateTime<chrono::Utc> { chrono::Utc::now() }
fn rows_of(c: &Connection, account: i64) -> i64 { one(c, &format!("SELECT count(*) FROM exchange_account_rows WHERE account_id = {account}")) }
fn number_one_rows(c: &Connection) -> i64 { one(c, "SELECT count(*) FROM account_transactions a WHERE NOT EXISTS (SELECT 1 FROM exchange_account_rows m WHERE m.account_transaction_id = a.id)") }
fn live(c: &Connection, account: i64) -> bool { one(c, &format!("SELECT removed_at IS NULL FROM exchange_accounts WHERE id = {account}")) }

/// The reported shape: one Kraken account connected twice, the second key then deleted. Both accounts hold the same synced
/// history (3 trades and a deposit, the venue's answer on each), the same balances and the same daily snapshots; account 2
/// has no key and no bot (its bot moved to account 1), and its rows carry no key (a key's delete nulls it).
fn copied() -> (tempfile::TempDir, store::Opened, Two) {
    let (d, o) = install();
    let c = &o.primary;
    let two = Two::kraken(c, &seed::cipher());
    deltabadger::identity::place_bot(c, two.bots[1], two.seeded.user_id, two.seeded.exchange_id, Some(two.accounts[0]), now()).unwrap();
    for n in [0, 1] {
        for i in 0..3 { two.trade(c, n, 0, &format!("trade-{i}"), "1", &format!("2026-09-0{} 10:00:00", i + 1)); }
        let deposit = two.row(c, n, 4, "EUR", "500", Some("deposit-0"), None, "2026-08-30 10:00:00");
        c.execute("UPDATE account_transactions SET raw_data = json_object('refid', 'deposit-0') WHERE id = ?1", [deposit]).unwrap();
        snapshot(c, &two, n, "2026-09-03", "300", false);
    }
    // Each account's last complete read: account 2's by its key before it went, account 1's by its current key.
    for n in [1, 0] { common::two_accounts::read_balances(c, two.seeded.user_id, two.id(n), two.keys[n], &[(two.seeded.btc, "3")], "2026-09-20 10:00:00"); }
    c.execute("DELETE FROM exchange_account_keys WHERE api_key_id = ?1", [two.keys[1]]).unwrap();
    c.execute("UPDATE account_transactions SET api_key_id = NULL WHERE api_key_id = ?1", [two.keys[1]]).unwrap();
    c.execute("DELETE FROM api_keys WHERE id = ?1", [two.keys[1]]).unwrap();
    (d, o, two)
}
fn snapshot(c: &Connection, two: &Two, n: usize, date: &str, value: &str, partial: bool) {
    c.execute("INSERT INTO exchange_account_snapshots (user_id, exchange_id, date, value_usd, invested_usd, held_value_usd, held_cost_usd, partial, created_at, updated_at, account_id) \
               VALUES (?1, ?2, ?3, ?4, '300', ?4, '300', ?5, 'now', 'now', ?6)", params![two.seeded.user_id, two.seeded.exchange_id, date, value, partial, two.id(n)]).unwrap();
}
/// A row of account 2 written after its key went (no key named), a venue's answer stored with it.
fn k_row(c: &Connection, two: &Two, entry_type: i64, id: Option<&str>, at: &str) -> i64 {
    let scope = &two.scopes[1];
    c.execute("INSERT INTO account_transactions (user_id, api_key_id, exchange_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, tx_id, transacted_at, \
               raw_data, manual_values, transfer_link_rejected, created_at, updated_at) VALUES (?1, NULL, ?2, ?3, 'BTC', '1', 'EUR', '100', ?4, ?5, json_object('refid', ?6), '{}', 0, ?5, ?5)",
              params![two.seeded.user_id, two.seeded.exchange_id, entry_type, scope.stored(id), at, id.unwrap_or("none")]).unwrap();
    let row = c.last_insert_rowid();
    deltabadger::venue_ids::after_insert(c, scope, row, id).unwrap();
    row
}
fn kept(c: &Connection, two: &Two) -> Kept { copies::check(c, two.id(1), two.id(0), now()).unwrap().unwrap_err() }

#[test]
fn a_keyless_copy_is_joined_and_tombstoned_with_nothing_of_the_survivor_changed() {
    let (_d, o, two) = copied();
    let c = &o.primary;
    // Today's partial point of each account (each its own read's moment) differs, and does not keep the copy.
    let today = now().date_naive().to_string();
    snapshot(c, &two, 0, &today, "301", true);
    snapshot(c, &two, 1, &today, "302", true);
    let survivor_before = (number_one_rows(c), one::<i64>(c, &format!("SELECT count(*) FROM exchange_account_snapshots WHERE account_id = {}", two.id(0))));
    assert_eq!(rows_of(c, two.id(1)), 4);
    let done = copies::run_all(c, now()).unwrap();
    assert_eq!(done, vec![(two.seeded.user_id, two.id(1), two.id(0), 4)]);
    assert!(!live(c, two.id(1)), "tombstoned");
    assert_eq!(rows_of(c, two.id(1)), 0);
    assert_eq!(one::<i64>(c, &format!("SELECT count(*) FROM exchange_account_balances WHERE account_id = {}", two.id(1))), 0);
    assert_eq!(one::<i64>(c, &format!("SELECT count(*) FROM exchange_account_snapshots WHERE account_id = {}", two.id(1))), 0);
    assert_eq!((number_one_rows(c), one::<i64>(c, &format!("SELECT count(*) FROM exchange_account_snapshots WHERE account_id = {}", two.id(0)))), survivor_before,
               "nothing of account 1 changed");
    assert_eq!(one::<i64>(c, &format!("SELECT count(*) FROM api_keys WHERE id = {}", two.keys[0])), 1);
    assert_eq!(deltabadger::identity::label(c, two.id(0)).unwrap().plain(), "Kraken", "one live account: no number");
    assert!(copies::run_all(c, now()).unwrap().is_empty(), "nothing left to join");
}

/// Each case leaves both accounts as they were, and says why.
#[test]
fn anything_of_its_own_or_any_disagreement_keeps_the_account() {
    type Case = (&'static str, fn(&Connection, &Two), fn(&Kept) -> bool);
    let cases: [Case; 21] = [
        ("a placeholder id on both", |c, two| {
            let w = two.trade(c, 0, 0, "BTCEUR--", "1", "2026-09-08 10:00:00");
            let k = k_row(c, two, 0, Some("BTCEUR--"), "2026-09-08 10:00:00");
            c.execute("UPDATE account_transactions SET raw_data = (SELECT raw_data FROM account_transactions WHERE id = ?1) WHERE id = ?2", [w, k]).unwrap();
        }, |k| *k == Kept::Unmatched),
        ("unreadable answers on both twins", |c, two| { c.execute(&format!("UPDATE account_transactions SET raw_data = 'not json' WHERE tx_id = 'trade-1' OR id IN (SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = {} AND venue_tx_id = 'trade-1')", two.id(1)), []).unwrap(); }, |k| *k == Kept::Differs),
        ("a note reading null only the copy has", |c, two| { c.execute(&format!("UPDATE account_transactions SET description = 'null' WHERE id IN (SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = {})", two.id(1)), []).unwrap(); }, |k| *k == Kept::Differs),
        ("account 1's balances not read by its current key", |c, two| { c.execute("UPDATE api_keys SET key = 'replaced' WHERE id = ?1", [two.keys[0]]).unwrap(); }, |k| *k == Kept::Balances),
        ("a total that differs with no movement since the copy's read", |c, two| { c.execute(&format!("UPDATE exchange_account_balances SET free = '2' WHERE account_id = {}", two.id(0)), []).unwrap(); }, |k| *k == Kept::Balances),
        ("a recent partial day account 1 lacks", |c, two| { snapshot(c, two, 1, &now().date_naive().to_string(), "300", true); }, |k| *k == Kept::Snapshots),
        ("a row account 1 lacks", |c, two| { k_row(c, two, 0, Some("trade-9"), "2026-09-09 10:00:00"); }, |k| *k == Kept::Unmatched),
        ("an id-less row", |c, two| { k_row(c, two, 4, None, "2026-09-09 10:00:00"); }, |k| *k == Kept::Unmatched),
        ("a twin with another amount", |c, two| { c.execute(&format!("UPDATE account_transactions SET base_amount = '2' WHERE id IN (SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = {} AND venue_tx_id = 'trade-1')", two.id(1)), []).unwrap(); }, |k| *k == Kept::Differs),
        ("a restored twin", |c, two| { c.execute(&format!("UPDATE account_transactions SET raw_data = '{{}}' WHERE id IN (SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = {} AND venue_tx_id = 'trade-0')", two.id(1)), []).unwrap(); }, |k| *k == Kept::Differs),
        ("a note only the copy has", |c, two| { c.execute(&format!("UPDATE account_transactions SET description = 'mine' WHERE id IN (SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = {})", two.id(1)), []).unwrap(); }, |k| *k == Kept::Differs),
        ("a row linked to one of the copy's", |c, two| {
            let target: i64 = one(c, &format!("SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = {} AND venue_tx_id = 'deposit-0'", two.id(1)));
            let withdrawal = two.row(c, 0, 5, "EUR", "500", Some("w-0"), None, "2026-08-29 10:00:00");
            c.execute("UPDATE account_transactions SET linked_transaction_id = ?2 WHERE id = ?1", [withdrawal, target]).unwrap();
        }, |k| *k == Kept::Linked),
        ("a link of the copy's that account 1 does not hold", |c, two| {
            let k_row = |id: &str| one::<i64>(c, &format!("SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = {} AND venue_tx_id = '{id}'", two.id(1)));
            c.execute("UPDATE account_transactions SET linked_transaction_id = ?2 WHERE id = ?1", [k_row("trade-0"), k_row("deposit-0")]).unwrap();
        }, |k| *k == Kept::Differs),
        ("fewer than three trades", |c, two| { c.execute(&format!("DELETE FROM account_transactions WHERE id IN (SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = {} AND venue_tx_id = 'trade-2')", two.id(1)), []).unwrap(); }, |k| *k == Kept::Unproven),
        ("a balance account 1 does not hold", |c, two| { c.execute(&format!("UPDATE exchange_account_balances SET free = '4' WHERE account_id = {}", two.id(1)), []).unwrap(); }, |k| *k == Kept::Balances),
        ("a past day with other figures", |c, two| { c.execute(&format!("UPDATE exchange_account_snapshots SET value_usd = '299' WHERE account_id = {}", two.id(1)), []).unwrap(); }, |k| *k == Kept::Snapshots),
        ("a past day account 1 lacks", |c, two| { snapshot(c, two, 1, "2026-09-04", "300", false); }, |k| *k == Kept::Snapshots),
        ("a bot", |c, two| { deltabadger::identity::place_bot(c, two.bots[1], two.seeded.user_id, two.seeded.exchange_id, Some(two.accounts[1]), now()).unwrap(); }, |k| matches!(k, Kept::Named(_))),
        ("a rule", |c, two| { two.rule(c, &seed::cipher(), 1, two.seeded.btc, 0); }, |k| matches!(k, Kept::Named(_))),
        ("a standalone order", |c, two| { two.standalone(c, 1, "done", Some("{\"kind\":\"placed\"}"), Some("s-1")); }, |k| matches!(k, Kept::Named(_))),
        ("a stored key, even an incorrect one", |c, two| {
            c.execute("INSERT INTO api_keys (user_id, exchange_id, key, secret, status, key_type, created_at, updated_at) VALUES (?1, ?2, 'k', 's', 2, 0, 'now', 'now')", [two.seeded.user_id, two.seeded.exchange_id]).unwrap();
            two.accounts[1].add_key(c, c.last_insert_rowid()).unwrap();
        }, |k| matches!(k, Kept::Named(_))),
    ];
    for (what, make, why) in cases {
        let (_d, o, two) = copied();
        let c = &o.primary;
        make(c, &two);
        let before = (rows_of(c, two.id(1)), number_one_rows(c));
        let reason = kept(c, &two);
        assert!(why(&reason), "{what}: {reason:?}");
        assert!(copies::run_all(c, now()).unwrap().is_empty(), "{what}");
        assert!(live(c, two.id(1)), "{what}");
        assert_eq!((rows_of(c, two.id(1)), number_one_rows(c)), before, "{what}: nothing changed");
    }
}

#[test]
fn an_account_with_keys_on_both_sides_is_left_to_the_duplicate_standing() {
    let (_d, o) = install();
    let c = &o.primary;
    let two = Two::kraken(c, &seed::cipher());
    for n in [0, 1] { for i in 0..3 { two.trade(c, n, 0, &format!("trade-{i}"), "1", &format!("2026-09-0{} 10:00:00", i + 1)); } }
    assert!(copies::candidates(c, two.seeded.user_id).unwrap().is_empty());
    assert!(copies::run_all(c, now()).unwrap().is_empty());
    assert!(live(c, two.id(1)));
}

#[test]
fn the_survivor_must_be_counted_and_read() {
    let (_d, o, two) = copied();
    let c = &o.primary;
    // Account 1 a standing duplicate (of a third, here): its rows are not counted, so the copy's would count nowhere.
    let third = two.third(c).id.unwrap();
    c.execute("INSERT INTO exchange_account_standings (duplicate_id, survivor_id, user_id, exchange_id, since, basis) VALUES (?1, ?2, ?3, ?4, 'now', '{}')",
              params![two.id(0), third, two.seeded.user_id, two.seeded.exchange_id]).unwrap();
    assert_eq!(kept(c, &two), Kept::Uncounted);
    c.execute("DELETE FROM exchange_account_standings", []).unwrap();
    // Account 1 with no live key: not a candidate, and the check finds nothing to join to.
    c.execute("UPDATE api_keys SET status = 2 WHERE id = ?1", [two.keys[0]]).unwrap();
    assert!(copies::candidates(c, two.seeded.user_id).unwrap().is_empty());
    assert_eq!(kept(c, &two), Kept::Gone);
}

#[test]
fn two_copies_of_one_account_are_both_joined() {
    let (_d, o, two) = copied();
    let c = &o.primary;
    let third = two.third(c);
    let scope = deltabadger::venue_ids::Scope::of(c, &third).unwrap();
    // Account 3 the same copy as account 2 (its rows, balances and day).
    let rows: Vec<(i64, String)> = c.prepare(&format!("SELECT m.account_transaction_id, m.venue_tx_id FROM exchange_account_rows m WHERE m.account_id = {}", two.id(1))).unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
    for (row, id) in rows {
        c.execute("INSERT INTO account_transactions (user_id, api_key_id, exchange_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, fee_currency, fee_amount, tx_id, transacted_at, raw_data, manual_values, transfer_link_rejected, created_at, updated_at) \
                   SELECT user_id, NULL, exchange_id, entry_type, base_currency, base_amount, quote_currency, quote_amount, fee_currency, fee_amount, NULL, transacted_at, raw_data, manual_values, transfer_link_rejected, created_at, updated_at FROM account_transactions WHERE id = ?1", [row]).unwrap();
        deltabadger::venue_ids::after_insert(c, &scope, c.last_insert_rowid(), Some(&id)).unwrap();
    }
    let id3 = third.id.unwrap();
    c.execute(&format!("INSERT INTO exchange_account_balances (user_id, exchange_id, asset_id, free, locked, usd_price, usd_value, priced_at, synced_at, created_at, updated_at, account_id) \
                        SELECT user_id, exchange_id, asset_id, free, locked, usd_price, usd_value, priced_at, synced_at, created_at, updated_at, {id3} FROM exchange_account_balances WHERE account_id = {}", two.id(1)), []).unwrap();
    c.execute(&format!("INSERT INTO exchange_account_snapshots (user_id, exchange_id, date, value_usd, invested_usd, held_value_usd, held_cost_usd, partial, created_at, updated_at, account_id) \
                        SELECT user_id, exchange_id, date, value_usd, invested_usd, held_value_usd, held_cost_usd, partial, created_at, updated_at, {id3} FROM exchange_account_snapshots WHERE account_id = {}", two.id(1)), []).unwrap();
    let done = copies::run_all(c, now()).unwrap();
    assert_eq!(done.iter().map(|d| (d.1, d.2)).collect::<Vec<_>>(), vec![(two.id(1), two.id(0)), (id3, two.id(0))]);
    assert!(!live(c, two.id(1)) && !live(c, id3) && live(c, two.id(0)));
}

#[test]
fn a_row_added_to_the_copy_after_listing_keeps_it() {
    let (_d, o, two) = copied();
    let c = &o.primary;
    let listed = copies::candidates(c, two.seeded.user_id).unwrap();
    assert_eq!(listed, vec![(two.id(1), two.id(0))]);
    k_row(c, &two, 0, Some("trade-late"), "2026-09-09 10:00:00");
    let tx = deltabadger::engine::model::immediate(c).unwrap();
    assert_eq!(copies::join(&tx, two.id(1), two.id(0), now()).unwrap(), Err(Kept::Unmatched), "re-read in the joining transaction");
    drop(tx);
    assert!(live(c, two.id(1)));
}

/// A transfer link between two of the copy's rows, held between their twins on account 1 too, goes with them.
#[test]
fn a_link_inside_the_copy_mirrored_on_the_survivor_is_joined() {
    let (_d, o, two) = copied();
    let c = &o.primary;
    let w_row = |id: &str| one::<i64>(c, &format!("SELECT id FROM account_transactions WHERE tx_id = '{id}'"));
    let k_row = |id: &str| one::<i64>(c, &format!("SELECT account_transaction_id FROM exchange_account_rows WHERE account_id = {} AND venue_tx_id = '{id}'", two.id(1)));
    for (from, to) in [(w_row("trade-0"), w_row("deposit-0")), (k_row("trade-0"), k_row("deposit-0"))] {
        c.execute("UPDATE account_transactions SET linked_transaction_id = ?2 WHERE id = ?1", [from, to]).unwrap();
    }
    assert_eq!(copies::run_all(c, now()).unwrap().len(), 1);
    assert!(!live(c, two.id(1)));
    assert_eq!(one::<i64>(c, &format!("SELECT linked_transaction_id FROM account_transactions WHERE id = {}", w_row("trade-0"))), w_row("deposit-0"), "account 1's link stays");
}

/// An order opened on account 1 since the copy's last read moves free into locked; a fill after it changes the total and
/// is in account 1's ledger. Neither keeps the copy.
#[test]
fn balances_that_moved_after_the_copys_last_read_are_joined() {
    let (_d, o, two) = copied();
    let c = &o.primary;
    c.execute(&format!("UPDATE exchange_account_balances SET free = '2', locked = '1' WHERE account_id = {}", two.id(0)), []).unwrap();
    two.trade(c, 0, 0, "trade-later", "0.5", "2026-09-21 10:00:00");
    c.execute(&format!("UPDATE exchange_account_balances SET free = '2.5' WHERE account_id = {}", two.id(0)), []).unwrap();
    assert_eq!(copies::run_all(c, now()).unwrap().len(), 1);
    assert!(!live(c, two.id(1)));
}

// ---- a proved pair merges by itself (merge::auto_one, run by the same job after the copies) ----


/// Kraken with two keyed accounts a stored standing proves one (equal fingerprints), each read just now.
fn proved() -> (tempfile::TempDir, store::Opened, Two) {
    let (d, o) = install();
    let c = &o.primary;
    let two = Two::kraken(c, &seed::cipher());
    common::two_accounts::stamp_ledgers(c, two.seeded.user_id);
    two.fingerprint(c, 0, Some("fp"));
    two.fingerprint(c, 1, Some("fp"));
    read_now(c, &two);
    (d, o, two)
}
/// Every sync of the pair just ran, as the syncs a stale pair wakes leave it.
fn read_now(c: &Connection, two: &Two) {
    fresh(c, two.seeded.user_id, two.seeded.exchange_id, &now_text());
    deltabadger::identity::reconsider(c, two.seeded.user_id, two.seeded.exchange_id, now()).unwrap();
}
fn standing(c: &Connection, two: &Two) -> bool { !deltabadger::identity::duplicates(c, two.seeded.user_id).unwrap().is_empty() }

#[tokio::test(flavor = "current_thread")]
async fn a_proved_pair_merges_by_itself() {
    let (_d, o, two) = proved();
    let c = &o.primary;
    assert!(standing(c, &two));
    let (outcome, wakers) = run_copies(c, None).await;
    assert_eq!(outcome, Outcome::Done);
    assert!(!live(c, two.id(1)), "the duplicate is tombstoned");
    assert_eq!(one::<i64>(c, &format!("SELECT count(*) FROM api_keys WHERE id = {}", two.keys[1])), 0, "its key went (the survivor's correct one stays)");
    assert_eq!(one::<i64>(c, &format!("SELECT count(*) FROM exchange_account_bots WHERE account_id = {}", two.id(1))), 0, "its bot trades on the survivor");
    assert!(wakers.contains(&(deltabadger::tracker::jobs::TRACKER_LEDGER.to_string(), Some(two.seeded.user_id.to_string()))), "the user's figures are rebuilt: {wakers:?}");
    assert_eq!(one::<i64>(c, "SELECT count(*) FROM app_configs WHERE key LIKE 'rust_merge_%'"), 0, "nothing of the pair is kept");
    assert!(blocked(c, two.seeded.user_id, two.id(1)).is_none());
    assert_eq!(run_copies(c, None).await.0, Outcome::NothingNew, "nothing left to merge");
}

/// Each refusal writes nothing and keeps both accounts; one the user resolves is kept for Settings, any other is not; the
/// next run after the cause is gone merges.
#[tokio::test(flavor = "current_thread")]
async fn each_refusal_keeps_both_and_retries() {
    let user_of = |two: &Two| two.seeded.user_id;
    // In flight: a placement intent. Nothing for the user to do.
    let (_d, o, two) = proved();
    let c = &o.primary;
    c.execute("UPDATE bots SET transient_data = json_set(transient_data, '$.rust_placement', json('{\"x\":1}')) WHERE id = ?1", [two.bots[1]]).unwrap();
    assert_eq!(run_copies(c, None).await.0, Outcome::NothingNew);
    assert!(live(c, two.id(1)) && blocked(c, user_of(&two), two.id(1)).is_none(), "in flight: kept, no reason shown");
    c.execute("UPDATE bots SET transient_data = json_remove(transient_data, '$.rust_placement') WHERE id = ?1", [two.bots[1]]).unwrap();
    read_now(c, &two);
    assert_eq!(run_copies(c, None).await.0, Outcome::Done);
    assert!(!live(c, two.id(1)), "merged once it settled");

    // Stale: the syncs the live check needs are woken, once an hour.
    let (_d, o, two) = proved();
    let c = &o.primary;
    fresh(c, user_of(&two), two.seeded.exchange_id, &(chrono::Utc::now() - chrono::Duration::hours(1)).format("%Y-%m-%d %H:%M:%S").to_string());
    let (outcome, wakers) = run_copies(c, None).await;
    assert_eq!(outcome, Outcome::NothingNew);
    assert!(live(c, two.id(1)) && blocked(c, user_of(&two), two.id(1)).is_none());
    let woken = |wakers: &Vec<(String, Option<String>)>| two.keys.iter().filter(|k| wakers.contains(&(deltabadger::sync::jobs::LEDGER_SYNC.to_string(), Some(k.to_string())))).count();
    assert_eq!(woken(&wakers), 2, "both ledger syncs woken");
    let (_, wakers) = run_copies(c, None).await;
    assert_eq!(woken(&wakers), 0, "not again within the hour");
    read_now(c, &two);
    assert_eq!(run_copies(c, None).await.0, Outcome::Done);
    assert!(!live(c, two.id(1)));

    // A conflict: the user's to resolve; the reason names the records.
    let (_d, o, two) = proved();
    let c = &o.primary;
    two.order(c, 0, common::two_accounts::SHARED_ORDER, 0, Some(2));
    two.order(c, 1, common::two_accounts::SHARED_ORDER, 0, Some(2));
    run_copies(c, None).await;
    let (kind, lines) = blocked(c, user_of(&two), two.id(1)).expect("a reason for Settings");
    assert_eq!(kind, "conflict");
    assert!(lines.iter().any(|l| l.contains("2026-09-02 buy")), "{lines:?}");
    assert!(live(c, two.id(1)));
    c.execute("DELETE FROM transactions", []).unwrap();
    c.execute("DELETE FROM exchange_account_transactions", []).unwrap();
    read_now(c, &two);
    assert_eq!(run_copies(c, None).await.0, Outcome::Done);
    assert!(!live(c, two.id(1)) && blocked(c, user_of(&two), two.id(1)).is_none());

    // Withdrawal keys: a rule of the duplicate's would withdraw with the survivor's key.
    let (_d, o, two) = proved();
    let c = &o.primary;
    c.execute("INSERT INTO api_keys (user_id, exchange_id, key, secret, status, key_type, created_at, updated_at) VALUES (?1, ?2, 'w-0', 'w', 1, 1, '2026-01-01', '2026-01-01')",
              [two.seeded.user_id, two.seeded.exchange_id]).unwrap();
    two.accounts[0].add_key(c, c.last_insert_rowid()).unwrap();
    two.fingerprint(c, 0, Some("fp"));
    let rule = two.rule(c, &seed::cipher(), 1, two.seeded.btc, 0);
    read_now(c, &two);
    run_copies(c, None).await;
    assert_eq!(blocked(c, user_of(&two), two.id(1)).map(|b| b.0).as_deref(), Some("withdrawal_keys"));
    assert!(live(c, two.id(1)));
    c.execute("UPDATE exchange_account_rules SET status = 3 WHERE id = ?1", [rule]).unwrap();
    read_now(c, &two);
    assert_eq!(run_copies(c, None).await.0, Outcome::Done);
    assert!(!live(c, two.id(1)));

    // Unreadable: no key can read the survivor's balances.
    let (_d, o, two) = proved();
    let c = &o.primary;
    c.execute("UPDATE api_keys SET status = 2 WHERE id = ?1", [two.keys[0]]).unwrap();
    run_copies(c, None).await;
    assert_eq!(blocked(c, user_of(&two), two.id(1)), Some(("unreadable".to_string(), vec![two.id(0).to_string()])));
    c.execute("UPDATE api_keys SET status = 1 WHERE id = ?1", [two.keys[0]]).unwrap();
    two.fingerprint(c, 0, Some("fp"));
    read_now(c, &two);
    assert_eq!(run_copies(c, None).await.0, Outcome::Done);
    assert!(!live(c, two.id(1)));
}

/// A bot's resting order is no wait: it moves with its bot, and is handed to the kept trading key as a key replacement
/// hands it (a refresh request, marked unverified until the kept key identifies it).
#[tokio::test(flavor = "current_thread")]
async fn a_resting_bot_order_moves_with_its_bot() {
    let (_d, o, two) = proved();
    let c = &o.primary;
    let order = two.order(c, 1, "open-2", 0, Some(1));
    assert_eq!(run_copies(c, None).await.0, Outcome::Done);
    assert!(!live(c, two.id(1)));
    let data = |bot: i64, path: &str| one::<Option<String>>(c, &format!("SELECT CAST(json_extract(transient_data, '{path}') AS TEXT) FROM bots WHERE id = {bot}"));
    assert_eq!(data(two.bots[1], "$.rust_open_orders_handoff").as_deref(), Some("1"));
    assert!(data(two.bots[1], "$.rust_orders_unverified").is_some_and(|ids| ids.contains(&order.to_string())));
    assert!(data(two.bots[0], "$.rust_open_orders_handoff").is_none(), "the survivor's bot keeps its key: nothing handed");
    assert_eq!(one::<i64>(c, &format!("SELECT count(*) FROM exchange_account_transactions WHERE account_id = {}", two.id(1))), 0, "the order is the survivor's");
}

/// A placed standalone order is read from its venue through the job's venues: resting, the pair waits (nothing written,
/// no reason shown); once the venue says filled it is recorded terminal and the pair merges, its log on the survivor.
#[tokio::test(flavor = "current_thread")]
async fn a_filled_standalone_order_is_recorded_then_merged() {
    use wiremock::{matchers, Mock, MockServer, ResponseTemplate};
    let (_d, o) = install();
    let c = &o.primary;
    let kraken = Two::kraken(c, &seed::cipher());
    let alpaca = Two::venue(c, &seed::cipher(), &kraken.seeded, "Exchanges::Alpaca", "Alpaca");
    alpaca.fingerprint(c, 0, Some("fp"));
    alpaca.fingerprint(c, 1, Some("fp"));
    // The fixture's EUR-quoted bots cannot run on Alpaca (the eligibility guard refuses a merge while they are scheduled).
    for bot in alpaca.bots { c.execute("UPDATE bots SET status = 2 WHERE id = ?1", [bot]).unwrap(); }
    let order = alpaca.standalone(c, 1, "done", Some(r#"{"kind":"placed","order_id":"L-1"}"#), Some("L-1"));
    let server = MockServer::start().await;
    let answer = |status: &str| ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "L-1", "client_order_id": "c", "status": status, "symbol": "BTC/EUR",
        "side": "buy", "type": "limit", "order_type": "limit", "qty": "0.001", "filled_qty": if status == "filled" { "0.001" } else { "0" }, "filled_avg_price": if status == "filled" { Some("60000") } else { None },
        "limit_price": "60000", "asset_class": "crypto"}));
    Mock::given(matchers::method("GET")).and(matchers::path("/v2/orders/L-1")).respond_with(answer("new")).up_to_n_times(1).mount(&server).await;
    Mock::given(matchers::method("GET")).and(matchers::path("/v2/orders/L-1")).respond_with(answer("filled")).mount(&server).await;
    let uri = server.uri();
    let venues = || Some(deltabadger::venue::alpaca::LiveFactory::for_install(c, &seed::cipher()).on_hosts(deltabadger::venue::alpaca::Hosts { paper: uri.clone(), live: uri.clone(), data: uri.clone() }));
    fresh(c, alpaca.seeded.user_id, alpaca.seeded.exchange_id, &now_text());
    deltabadger::identity::reconsider(c, alpaca.seeded.user_id, alpaca.seeded.exchange_id, now()).unwrap();
    run_copies(c, venues()).await;
    assert!(live(c, alpaca.id(1)) && blocked(c, alpaca.seeded.user_id, alpaca.id(1)).is_none(), "resting: the pair waits");
    assert!(one::<Option<String>>(c, &format!("SELECT json_extract(outcome, '$.terminal') FROM rust_api_orders WHERE id = {order}")).is_none());
    fresh(c, alpaca.seeded.user_id, alpaca.seeded.exchange_id, &now_text());
    assert_eq!(run_copies(c, venues()).await.0, Outcome::Done);
    assert!(!live(c, alpaca.id(1)));
    assert_eq!(one::<String>(c, &format!("SELECT json_extract(outcome, '$.terminal') FROM rust_api_orders WHERE id = {order}")), "filled");
    assert_eq!(one::<i64>(c, &format!("SELECT account_id FROM rust_api_order_standalone WHERE order_id = {order}")), alpaca.id(0), "its log is the survivor's");
    common::drop_mock_server(server).await;
}

/// The pairs least recently tried go first (never tried before any): a pair cut short by its venue goes to the back.
#[test]
fn pairs_are_tried_oldest_first() {
    let (_d, o) = install();
    let c = &o.primary;
    let kraken = Two::kraken(c, &seed::cipher());
    let alpaca = Two::venue(c, &seed::cipher(), &kraken.seeded, "Exchanges::Alpaca", "Alpaca");
    common::two_accounts::stamp_ledgers(c, kraken.seeded.user_id);
    for two in [&kraken, &alpaca] { two.fingerprint(c, 0, Some("fp")); two.fingerprint(c, 1, Some("fp")); }
    let order = |c: &Connection| deltabadger::merge::auto_pairs(c).unwrap().into_iter().map(|(_, d, _, _)| d).collect::<Vec<_>>();
    assert_eq!(order(c), vec![kraken.id(1), alpaca.id(1)]);
    deltabadger::merge::stamp_tried(c, kraken.id(1), kraken.id(0), now()).unwrap();
    assert_eq!(order(c), vec![alpaca.id(1), kraken.id(1)], "the tried pair goes after the untried one");
    deltabadger::merge::stamp_tried(c, alpaca.id(1), alpaca.id(0), now() + chrono::Duration::seconds(1)).unwrap();
    assert_eq!(order(c), vec![kraken.id(1), alpaca.id(1)], "then the oldest attempt first");
}
