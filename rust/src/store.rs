//! Who creates the files: on an install 2.x prepared (2.x), 2.x created them. On an empty STORAGE_DIR, `run` and
//! `serve` create a 3.0 install (`bootstrap`, under the engine lock): the primary and an empty queue, never cache or
//! cable (D-BOOT-NO-CACHE-CABLE: Rust never reads them). Every other command, and `check`, refuses a missing install and
//! never creates a database file; Rust never creates a queue for an install whose primary exists. Rust checks both
//! files read-only and refuses anything that is not exactly what this build knows, before any write.
//!
//! Rust's own tables come from its own migrations (rust/migrations, embedded by build.rs), recorded in
//! `rust_schema_migrations`; 2.x's `schema_migrations` is never touched. `check` reports the ones not yet applied,
//! `migrate` applies them (only `run`/`serve`, under the engine lock), and `open` works with them pending.
use crate::lease::EngineLock;
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

include!(concat!(env!("OUT_DIR"), "/migrations.rs"));
include!(concat!(env!("OUT_DIR"), "/rust_migrations.rs"));

#[path = "../migration_registry.rs"]
mod migration_registry;

/// One Rust migration: rust/migrations/<version>_<name>.sql.
#[derive(Debug, Clone, Copy)]
pub struct Migration<'a> {
    pub version: &'a str,
    pub name: &'a str,
    pub sql: &'a str,
}

/// Rust's migrations, the structure of each table one creates (a rebuild adds the table's new contract at its own
/// version), keyed by that migration's version, and each (version, table) a migration removes (a rename's old name).
pub struct Registry<'a> {
    pub migrations: &'a [Migration<'a>],
    pub tables: &'a [(&'a str, TableContract)],
    pub retired: &'a [(&'a str, &'a str)],
}

impl Registry<'_> {
    /// Every table Rust owns: its migrations table and each table a migration creates, retired ones included (they are
    /// Rust-born: a copy from before their retirement still has them).
    pub fn owned_tables(&self) -> Vec<&str> {
        let mut seen = BTreeSet::new();
        std::iter::once(RUST_MIGRATIONS_TABLE).chain(self.tables.iter().map(|(_, t)| t.name)).filter(|t| seen.insert(*t)).collect()
    }

    /// `owned_tables` that the newest migrations leave: the ones not retired after their newest contract.
    pub fn live_tables(&self) -> Vec<&str> {
        self.owned_tables().into_iter().filter(|t| {
            let created = self.tables.iter().filter(|(_, c)| c.name == *t).map(|(v, _)| *v).max();
            let retired = self.retired.iter().filter(|(_, r)| r == t).map(|(v, _)| *v).max();
            retired.is_none_or(|r| created.is_some_and(|c| c > r))
        }).collect()
    }

    /// The tables pending migrations replace (a retirement, or a new contract for a table an earlier one contracts) that
    /// `c` has now, with those migrations' versions (D-B11-9-REPLACEMENT-PENDING).
    fn replaced_now(&self, c: &Connection, pending: &[String]) -> rusqlite::Result<(Vec<String>, Vec<String>)> {
        let (mut versions, mut tables) = (BTreeSet::new(), BTreeSet::new());
        let rebuilt = self.tables.iter().filter(|(v, t)| self.tables.iter().any(|(w, u)| u.name == t.name && w < v)).map(|(v, t)| (*v, t.name));
        for (version, table) in self.retired.iter().copied().chain(rebuilt).filter(|(v, _)| pending.iter().any(|p| p == v)) {
            if c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [table], |r| r.get(0))? {
                versions.insert(version.to_string());
                tables.insert(table.to_string());
            }
        }
        Ok((versions.into_iter().collect(), tables.into_iter().collect()))
    }
}

// Each Rust table's contract, with the version of the migration that creates it. Extend with every Rust migration.
const RUST_TABLES: &[(&str, TableContract)] = &[
    ("20261022000001", TableContract { name: "exchange_accounts", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("fingerprint", "TEXT", false),
        ("account_id_enc", "BLOB", false), ("created_at", "TEXT", true), ("updated_at", "TEXT", true)], unique_indexes: &[&["user_id", "exchange_id"]] }),
    ("20261022000001", TableContract { name: "exchange_account_credentials", columns: &[
        ("api_key_id", "INTEGER", false), ("exchange_id", "INTEGER", true), ("material_digest", "TEXT", false), ("observed_credential_version", "TEXT", false),
        ("fingerprint", "TEXT", false), ("account_id_enc", "BLOB", false), ("observed_at", "TEXT", false), ("last_failure_at", "TEXT", false),
        ("last_failure_code", "TEXT", false)], unique_indexes: &[] }),
    ("20261022000001", TableContract { name: "exchange_account_imports", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("fingerprint", "TEXT", true),
        ("account_id_enc", "BLOB", true), ("observed_at", "TEXT", true)], unique_indexes: &[] }),
    ("20261022000002", TableContract { name: "import_rows", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("row_id", "TEXT", true), ("account_type", "TEXT", true),
        ("currency", "TEXT", true), ("side", "TEXT", true), ("amount", "TEXT", true), ("fee", "TEXT", true), ("transacted_at", "TEXT", true),
        ("remark", "TEXT", true), ("row_type", "TEXT", true), ("created_at", "TEXT", true)], unique_indexes: &[&["user_id", "exchange_id", "row_id"]] }),
    ("20261023000001", TableContract { name: "import_cutoffs", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("class", "TEXT", true), ("cutoff_at", "TEXT", true),
        ("updated_at", "TEXT", true)], unique_indexes: &[&["user_id", "exchange_id", "class"]] }),
    ("20261024000001", TableContract { name: "ibkr_conids", columns: &[
        ("conid", "INTEGER", false), ("asset_id", "INTEGER", true), ("created_at", "TEXT", true)], unique_indexes: &[] }),
    ("20261024000002", TableContract { name: "ibkr_bindings", columns: &[
        ("api_key_id", "INTEGER", false), ("account_ref", "TEXT", true), ("account_fingerprint", "TEXT", true), ("account_id_enc", "TEXT", true),
        ("bound_at", "TEXT", true)], unique_indexes: &[] }),
    ("20261024000002", TableContract { name: "ibkr_bot_accounts", columns: &[
        ("bot_id", "INTEGER", false), ("account_ref", "TEXT", true), ("account_id_enc", "TEXT", true), ("created_at", "TEXT", true)], unique_indexes: &[] }),
    ("20261025000002", TableContract { name: "ibkr_reservations", columns: &[
        ("id", "INTEGER", false), ("api_key_id", "INTEGER", true), ("account_ref", "TEXT", true), ("conid", "INTEGER", true), ("bot_id", "INTEGER", true),
        ("cl_ord_id", "TEXT", true), ("transaction_id", "INTEGER", false), ("quantity", "TEXT", true), ("created_at", "TEXT", true),
        ("released_at", "TEXT", false)], unique_indexes: &[&["cl_ord_id"]] }),
    ("20261026000001", TableContract { name: "rust_rule_evaluations", columns: &[
        ("id", "INTEGER", false), ("rule_id", "INTEGER", true), ("source", "TEXT", true), ("created_at", "TEXT", true), ("consumed_at", "TEXT", false), ("outcome", "TEXT", false)], unique_indexes: &[&["rule_id", "source"]] }),
    ("20261026000001", TableContract { name: "rust_withdrawal_intents", columns: &[
        ("owner", "TEXT", true), ("evaluation_id", "INTEGER", false), ("state", "TEXT", true), ("client_id", "TEXT", true), ("created_at", "TEXT", true), ("api_key_id", "INTEGER", true), ("credential_digest", "TEXT", true), ("host", "TEXT", true), ("account_scope", "TEXT", true), ("key_identity", "TEXT", true), ("params_enc", "TEXT", true), ("fee_basis", "TEXT", true), ("budget", "TEXT", true), ("free_balance", "TEXT", true), ("venue_id", "TEXT", false), ("reason", "TEXT", false)], unique_indexes: &[&["owner"]] }),
    ("20261026000001", TableContract { name: "rust_withdrawal_ids", columns: &[
        ("exchange_id", "INTEGER", true), ("venue_id", "TEXT", true), ("owner", "TEXT", true), ("settled_at", "TEXT", true), ("source", "TEXT", true)], unique_indexes: &[&["exchange_id", "venue_id"]] }),
    ("20261026000001", TableContract { name: "rust_rails_attempt_acks", columns: &[
        ("rule_log_id", "INTEGER", false), ("rule_id", "INTEGER", true), ("resolution", "TEXT", true), ("venue_id", "TEXT", false), ("at", "TEXT", true)], unique_indexes: &[] }),
    ("20261026000001", TableContract { name: "rust_rails_job_acks", columns: &[
        ("active_job_id", "TEXT", true), ("rule_id", "INTEGER", true), ("resolution", "TEXT", true), ("venue_id", "TEXT", false), ("at", "TEXT", true)], unique_indexes: &[&["active_job_id"]] }),
    ("20261026000001", TableContract { name: "rust_recorder_runs", columns: &[
        ("scenario_id", "TEXT", true), ("account_ref", "TEXT", true), ("destination_digest", "TEXT", true), ("amount", "TEXT", true), ("evaluation_id", "INTEGER", true), ("outcome", "TEXT", false), ("created_at", "TEXT", true)], unique_indexes: &[&["scenario_id"]] }),

    ("20261028000001", TableContract { name: "rust_rule_log_origins", columns: &[
        ("rule_log_id", "INTEGER", false), ("owner", "TEXT", true), ("client_id", "TEXT", false), ("created_at", "TEXT", true)], unique_indexes: &[] }),
    ("20261028000001", TableContract { name: "rust_withdrawal_candidates", columns: &[
        ("owner", "TEXT", true), ("client_id", "TEXT", true), ("candidates", "TEXT", true)], unique_indexes: &[&["owner"]] }),
    ("20261030000001", TableContract { name: "kucoin_coverage", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("source", "TEXT", true), ("start_at", "TEXT", true),
        ("end_at", "TEXT", true), ("updated_at", "TEXT", true)], unique_indexes: &[] }),
    ("20261030000001", TableContract { name: "kucoin_withheld_fills", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("tx_id", "TEXT", true), ("transacted_at", "TEXT", true),
        ("entry", "TEXT", true), ("created_at", "TEXT", true)], unique_indexes: &[&["user_id", "exchange_id", "tx_id"]] }),
    ("20261031000001", TableContract { name: "rust_api_orders", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("bot_id", "INTEGER", false), ("side", "TEXT", true), ("amount", "TEXT", true),
        ("amount_type", "TEXT", true), ("supplied", "TEXT", true), ("credential_version", "TEXT", false), ("state", "TEXT", true),
        ("cl_ord_id", "TEXT", false), ("outcome", "TEXT", false), ("created_at", "TEXT", true), ("send_by", "TEXT", true), ("taken_at", "TEXT", false)],
        unique_indexes: &[] }),
    ("20261101000001", TableContract { name: "rust_api_order_standalone", columns: &[
        ("order_id", "INTEGER", false), ("exchange_id", "INTEGER", true), ("ticker_id", "INTEGER", true), ("order_type", "TEXT", true), ("price", "TEXT", false),
        ("surface", "TEXT", true), ("identity", "TEXT", false), ("order_snapshot", "TEXT", false), ("external_id", "TEXT", false)],
        unique_indexes: &[] }),
    ("20261102000001", TableContract { name: "rust_tax_reports", columns: &[
        ("id", "INTEGER", false), ("request", "TEXT", true), ("user_id", "INTEGER", true), ("scope", "TEXT", true), ("country", "TEXT", true),
        ("year", "INTEGER", true), ("stablecoin_as_fiat", "INTEGER", true), ("locale", "TEXT", true), ("state", "TEXT", true),
        ("created_at", "TEXT", true), ("started_at", "TEXT", false), ("finished_at", "TEXT", false)],
        unique_indexes: &[&["request"]] }),
    ("20261103000001", TableContract { name: "nbp_rates", columns: &[("currency", "TEXT", true), ("date", "TEXT", true), ("rate", "TEXT", true)],
        unique_indexes: &[&["currency", "date"]] }),
    ("20261103000001", TableContract { name: "nbp_coverage", columns: &[("currency", "TEXT", true), ("from_date", "TEXT", true), ("to_date", "TEXT", true)],
        unique_indexes: &[] }),
    ("20261104000001", TableContract { name: "rust_tax_pl_carry", columns: &[("user_id", "INTEGER", true), ("year", "INTEGER", true), ("costs", "TEXT", true),
        ("updated_at", "TEXT", true)], unique_indexes: &[&["user_id", "year"]] }),
    ("20261105000001", TableContract { name: "cnb_rates", columns: &[("currency", "TEXT", true), ("date", "TEXT", true), ("rate", "TEXT", true)],
        unique_indexes: &[&["currency", "date"]] }),
    ("20261105000001", TableContract { name: "cnb_coverage", columns: &[("from_date", "TEXT", true), ("to_date", "TEXT", true)],
        unique_indexes: &[] }),
    ("20261106000001", TableContract { name: "estv_crypto_values", columns: &[("year", "INTEGER", true), ("symbol", "TEXT", true), ("value", "TEXT", false)],
        unique_indexes: &[&["year", "symbol"]] }),
    ("20261107000001", TableContract { name: "rust_idempotency_orders", columns: &[("key_id", "INTEGER", false), ("order_id", "INTEGER", false)],
        unique_indexes: &[] }),
    ("20261108000001", TableContract { name: "rust_rails_unrecorded", columns: &[("id", "INTEGER", false), ("bot_id", "INTEGER", true),
        ("source", "TEXT", true), ("source_ref", "INTEGER", true), ("span_from", "TEXT", true), ("span_to", "TEXT", true), ("scope", "TEXT", false),
        ("collected_at", "TEXT", true), ("reported_at", "TEXT", false), ("outcome", "TEXT", false)], unique_indexes: &[&["source", "source_ref"]] }),
    ("20261109000001", TableContract { name: "rust_rails_unrecorded_live", columns: &[("obligation_id", "INTEGER", false), ("stamp", "TEXT", true),
        ("attempts", "INTEGER", true), ("refused_at", "TEXT", false), ("last_at", "TEXT", false)], unique_indexes: &[] }),
    ("20261110000001", TableContract { name: "rust_rails_unrecorded_offers", columns: &[("id", "INTEGER", false), ("obligation_id", "INTEGER", true),
        ("external_id", "TEXT", true), ("symbol", "TEXT", true), ("facts", "TEXT", true)], unique_indexes: &[&["obligation_id", "external_id"]] }),
    ("20261110000001", TableContract { name: "rust_rails_unrecorded_resolutions", columns: &[("obligation_id", "INTEGER", false), ("resolution", "TEXT", true),
        ("offer_id", "INTEGER", false), ("transaction_id", "INTEGER", false), ("resolved_at", "TEXT", true), ("confirmed_base", "TEXT", false),
        ("confirmed_quote", "TEXT", false)], unique_indexes: &[] }),
    ("20261110000001", TableContract { name: "rust_rails_unrecorded_requests", columns: &[("obligation_id", "INTEGER", false), ("offer_id", "INTEGER", true),
        ("requested_at", "TEXT", true), ("attempts", "INTEGER", true), ("last_at", "TEXT", false)], unique_indexes: &[] }),
    ("20261110000001", TableContract { name: "rust_rails_unrecorded_notices", columns: &[("transaction_id", "INTEGER", true), ("kind", "TEXT", true),
        ("at", "TEXT", true)], unique_indexes: &[&["transaction_id", "kind"]] }),
    ("20261111000001", TableContract { name: "rust_index_rankings", columns: &[("index_id", "INTEGER", false), ("provider", "TEXT", true),
        ("fingerprint", "TEXT", true), ("ranked_at", "TEXT", true)], unique_indexes: &[] }),
    ("20261112000001", TableContract { name: "rust_index_retired", columns: &[("external_id", "TEXT", true), ("provider", "TEXT", true),
        ("retired_at", "TEXT", true)], unique_indexes: &[&["external_id", "provider"]] }),
    // B11-9 (D-B11-9-V2-NAMES): rust_withdrawal_ids rebuilt (its CHECK says 'v2'), the eight tables retired below renamed rust_v2_*.
    ("20261117000001", TableContract { name: "rust_withdrawal_ids", columns: &[
        ("exchange_id", "INTEGER", true), ("venue_id", "TEXT", true), ("owner", "TEXT", true), ("settled_at", "TEXT", true), ("source", "TEXT", true)], unique_indexes: &[&["exchange_id", "venue_id"]] }),
    ("20261117000001", TableContract { name: "rust_v2_attempt_acks", columns: &[
        ("rule_log_id", "INTEGER", false), ("rule_id", "INTEGER", true), ("resolution", "TEXT", true), ("venue_id", "TEXT", false), ("at", "TEXT", true)], unique_indexes: &[] }),
    ("20261117000001", TableContract { name: "rust_v2_job_acks", columns: &[
        ("active_job_id", "TEXT", true), ("rule_id", "INTEGER", true), ("resolution", "TEXT", true), ("venue_id", "TEXT", false), ("at", "TEXT", true)], unique_indexes: &[&["active_job_id"]] }),
    ("20261117000001", TableContract { name: "rust_v2_unrecorded", columns: &[("id", "INTEGER", false), ("bot_id", "INTEGER", true),
        ("source", "TEXT", true), ("source_ref", "INTEGER", true), ("span_from", "TEXT", true), ("span_to", "TEXT", true), ("scope", "TEXT", false),
        ("collected_at", "TEXT", true), ("reported_at", "TEXT", false), ("outcome", "TEXT", false)], unique_indexes: &[&["source", "source_ref"]] }),
    ("20261117000001", TableContract { name: "rust_v2_unrecorded_live", columns: &[("obligation_id", "INTEGER", false), ("stamp", "TEXT", true),
        ("attempts", "INTEGER", true), ("refused_at", "TEXT", false), ("last_at", "TEXT", false)], unique_indexes: &[] }),
    ("20261117000001", TableContract { name: "rust_v2_unrecorded_offers", columns: &[("id", "INTEGER", false), ("obligation_id", "INTEGER", true),
        ("external_id", "TEXT", true), ("symbol", "TEXT", true), ("facts", "TEXT", true)], unique_indexes: &[&["obligation_id", "external_id"]] }),
    ("20261117000001", TableContract { name: "rust_v2_unrecorded_resolutions", columns: &[("obligation_id", "INTEGER", false), ("resolution", "TEXT", true),
        ("offer_id", "INTEGER", false), ("transaction_id", "INTEGER", false), ("resolved_at", "TEXT", true), ("confirmed_base", "TEXT", false),
        ("confirmed_quote", "TEXT", false)], unique_indexes: &[] }),
    ("20261117000001", TableContract { name: "rust_v2_unrecorded_requests", columns: &[("obligation_id", "INTEGER", false), ("offer_id", "INTEGER", true),
        ("requested_at", "TEXT", true), ("attempts", "INTEGER", true), ("last_at", "TEXT", false)], unique_indexes: &[] }),
    ("20261117000001", TableContract { name: "rust_v2_unrecorded_notices", columns: &[("transaction_id", "INTEGER", true), ("kind", "TEXT", true),
        ("at", "TEXT", true)], unique_indexes: &[&["transaction_id", "kind"]] }),
    // #710 slice 1: exchange_accounts rebuilt (number, removed_at; one row per number), and key and bot membership.
    ("20261119000001", TableContract { name: "exchange_accounts", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("number", "INTEGER", true), ("fingerprint", "TEXT", false),
        ("account_id_enc", "BLOB", false), ("removed_at", "TEXT", false), ("created_at", "TEXT", true), ("updated_at", "TEXT", true)],
        unique_indexes: &[&["user_id", "exchange_id", "number"]] }),
    ("20261119000001", TableContract { name: "exchange_account_keys", columns: &[("api_key_id", "INTEGER", false), ("account_id", "INTEGER", true)], unique_indexes: &[] }),
    ("20261119000001", TableContract { name: "exchange_account_bots", columns: &[("bot_id", "INTEGER", false), ("account_id", "INTEGER", true)], unique_indexes: &[] }),
    // #710 slice 3: withdrawal rules by account (2.x's `rules` mirrors the number-1 ones).
    ("20261119000002", TableContract { name: "exchange_account_rules", columns: &[
        ("id", "INTEGER", false), ("account_id", "INTEGER", true), ("user_id", "INTEGER", true), ("type", "TEXT", true), ("status", "INTEGER", true),
        ("exchange_id", "INTEGER", true), ("asset_id", "INTEGER", false), ("address", "TEXT", false), ("settings", "TEXT", true),
        ("settings_changed_at", "TEXT", false), ("created_at", "TEXT", true), ("updated_at", "TEXT", true)],
        unique_indexes: &[&["account_id", "type", "asset_id"]] }),
    ("20261119000002", TableContract { name: "rust_api_order_standalone", columns: &[
        ("order_id", "INTEGER", false), ("account_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("ticker_id", "INTEGER", true), ("order_type", "TEXT", true),
        ("price", "TEXT", false), ("surface", "TEXT", true), ("identity", "TEXT", false), ("order_snapshot", "TEXT", false), ("external_id", "TEXT", false)],
        unique_indexes: &[] }),
    // Its unique index is on (coalesce(account_id, -exchange_id), venue_id): an expression the contract cannot name.
    ("20261119000002", TableContract { name: "rust_withdrawal_ids", columns: &[("account_id", "INTEGER", false),
        ("exchange_id", "INTEGER", true), ("venue_id", "TEXT", true), ("owner", "TEXT", true), ("settled_at", "TEXT", true), ("source", "TEXT", true)],
        unique_indexes: &[] }),
    // #710 slice 3: a bot's order's account (PLAN-710-4 §2's shape; slice 3 writes account_id only).
    ("20261119000002", TableContract { name: "exchange_account_transactions", columns: &[("transaction_id", "INTEGER", false), ("account_id", "INTEGER", true),
        ("venue_external_id", "TEXT", false)], unique_indexes: &[&["account_id", "venue_external_id"]] }),
    // #710 slice 4: a ledger row's account 2+ and its venue id (venue_ids); its trigger keeps a member's 2.x tx_id NULL.
    ("20261120000001", TableContract { name: "exchange_account_rows", columns: &[("account_transaction_id", "INTEGER", false), ("account_id", "INTEGER", true),
        ("venue_tx_id", "TEXT", false)], unique_indexes: &[&["account_id", "venue_tx_id"]] }),
    // #710 slice 4: a withheld KuCoin HF fill is its account's.
    ("20261120000002", TableContract { name: "kucoin_withheld_fills", columns: &[
        ("id", "INTEGER", false), ("account_id", "INTEGER", true), ("tx_id", "TEXT", true), ("transacted_at", "TEXT", true), ("entry", "TEXT", true),
        ("created_at", "TEXT", true)], unique_indexes: &[&["account_id", "tx_id"]] }),
    // #710 slice 5: balances and venue snapshots by account (sync::balance_store): 2.x's columns and types, account_id last.
    ("20261121000001", TableContract { name: "exchange_account_balances", columns: &[
        ("id", "integer", true), ("asset_id", "integer", true), ("created_at", "datetime(6)", true), ("exchange_id", "integer", true),
        ("free", "decimal(32,16)", true), ("locked", "decimal(32,16)", true), ("priced_at", "datetime(6)", false), ("synced_at", "datetime(6)", true),
        ("updated_at", "datetime(6)", true), ("usd_price", "decimal(20,8)", false), ("usd_value", "decimal(20,8)", false), ("user_id", "integer", true),
        ("account_id", "INTEGER", true)], unique_indexes: &[&["account_id", "asset_id"]] }),
    ("20261121000001", TableContract { name: "exchange_account_snapshots", columns: &[
        ("id", "integer", true), ("user_id", "integer", true), ("exchange_id", "integer", true), ("date", "date", true), ("value_usd", "decimal(20,8)", true),
        ("invested_usd", "decimal(20,8)", true), ("held_value_usd", "decimal(20,8)", false), ("held_cost_usd", "decimal(20,8)", false),
        ("partial", "boolean", true), ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true), ("account_id", "INTEGER", true)],
        unique_indexes: &[&["account_id", "date"]] }),
    // #710 slice 5: KuCoin HF coverage by account.
    ("20261121000002", TableContract { name: "kucoin_coverage", columns: &[
        ("id", "INTEGER", false), ("account_id", "INTEGER", true), ("source", "TEXT", true), ("start_at", "TEXT", true), ("end_at", "TEXT", true),
        ("updated_at", "TEXT", true)], unique_indexes: &[] }),
    // #878: the bot alert emails a user switched off.
    ("20261122000001", TableContract { name: "rust_email_alert_opt_outs", columns: &[("user_id", "INTEGER", true), ("alert", "TEXT", true)],
        unique_indexes: &[&["user_id", "alert"]] }),
    // #710 slice 7a: KuCoin export rows, the API's takeover cutoffs and import observations by account.
    ("20261124000002", TableContract { name: "import_rows", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("row_id", "TEXT", true), ("account_type", "TEXT", true),
        ("currency", "TEXT", true), ("side", "TEXT", true), ("amount", "TEXT", true), ("fee", "TEXT", true), ("transacted_at", "TEXT", true),
        ("remark", "TEXT", true), ("row_type", "TEXT", true), ("created_at", "TEXT", true), ("account_id", "INTEGER", true)], unique_indexes: &[&["account_id", "row_id"]] }),
    ("20261124000002", TableContract { name: "import_cutoffs", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("class", "TEXT", true), ("cutoff_at", "TEXT", true),
        ("updated_at", "TEXT", true), ("account_id", "INTEGER", true)], unique_indexes: &[&["account_id", "class"]] }),
    ("20261124000002", TableContract { name: "exchange_account_imports", columns: &[
        ("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true), ("fingerprint", "TEXT", true),
        ("account_id_enc", "BLOB", true), ("observed_at", "TEXT", true), ("account_id", "INTEGER", true)], unique_indexes: &[] }),
    // #710 slice 6: the stored duplicate standing (identity::reconsider).
    ("20261123000001", TableContract { name: "exchange_account_standings", columns: &[
        ("duplicate_id", "INTEGER", false), ("survivor_id", "INTEGER", true), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true),
        ("since", "TEXT", true), ("basis", "TEXT", true)], unique_indexes: &[] }),
    // #710 slice 7a rules N2/N7: proven fingerprints and each account's ledger reader generation.
    ("20261125000001", TableContract { name: "account_fingerprint_proofs", columns: &[("account_id", "INTEGER", false), ("created_at", "TEXT", true)], unique_indexes: &[] }),
    ("20261125000001", TableContract { name: "ledger_reader_generations", columns: &[("account_id", "INTEGER", false), ("generation", "INTEGER", true),
        ("reader", "INTEGER", false)], unique_indexes: &[] }),
    // #710 slice 7a rules N8/N4: each file-imported ledger row's importer, and the parked answers consumed.
    ("20261125000002", TableContract { name: "import_row_origins", columns: &[("transaction_id", "INTEGER", false), ("import_kind", "TEXT", true),
        ("created_at", "TEXT", true)], unique_indexes: &[] }),
    ("20261125000002", TableContract { name: "parked_answers", columns: &[("digest", "TEXT", false), ("created_at", "TEXT", true)], unique_indexes: &[] }),
    // #710 (PLAN-710-confirm): an import question's upload and the handles its page rendered.
    ("20261126000001", TableContract { name: "import_parked_uploads", columns: &[("token", "TEXT", false), ("user_id", "INTEGER", true), ("sha256", "TEXT", true),
        ("bytes_len", "INTEGER", true), ("format", "TEXT", true), ("filename", "TEXT", false), ("zone", "TEXT", false), ("gen", "INTEGER", true), ("state", "TEXT", true),
        ("expires_at", "TEXT", true), ("picks", "TEXT", true), ("created_at", "TEXT", true)], unique_indexes: &[] }),
    ("20261126000001", TableContract { name: "import_parked_choices", columns: &[("handle", "TEXT", false), ("token", "TEXT", true), ("gen", "INTEGER", true),
        ("kind", "TEXT", true), ("dest_json", "TEXT", true)], unique_indexes: &[] }),
    // #710 slice 7b: IBKR registrations, the IBKR accounts an exchange account holds history of, and each login's reads.
    ("20261126000002", TableContract { name: "ibkr_registrations", columns: &[("id", "INTEGER", false), ("user_id", "INTEGER", true), ("exchange_id", "INTEGER", true),
        ("target_account_id", "INTEGER", false), ("revision", "INTEGER", true), ("rsa_signature_key", "TEXT", true), ("rsa_encryption_key", "TEXT", true),
        ("dh_param", "TEXT", true), ("key", "TEXT", false), ("access_token", "TEXT", false), ("secret", "TEXT", false), ("ibkr_realm", "TEXT", false),
        ("status", "INTEGER", true), ("created_at", "TEXT", true), ("updated_at", "TEXT", true), ("baseline", "TEXT", false)], unique_indexes: &[] }),
    ("20261126000002", TableContract { name: "ibkr_account_evidence", columns: &[("account_id", "INTEGER", true), ("fingerprint", "TEXT", true), ("source", "TEXT", true)],
        unique_indexes: &[] }),
    ("20261126000002", TableContract { name: "ibkr_login_reads", columns: &[("login_digest", "TEXT", false), ("seq", "INTEGER", true), ("committed_seq", "INTEGER", true),
        ("committed_fingerprint", "TEXT", false)], unique_indexes: &[] }),
    // Delisted coins PR0: coin prices by identity.
    ("20261123000002", TableContract { name: "asset_prices", columns: &[("id", "INTEGER", false), ("external_id", "TEXT", true), ("currency", "TEXT", true),
        ("date", "TEXT", true), ("price", "TEXT", true)], unique_indexes: &[&["external_id", "currency", "date"]] }),
    ("20261127000001", TableContract { name: "rust_bot_group_members", columns: &[("bot_id", "INTEGER", true), ("index_external_id", "TEXT", true),
        ("asset_id", "INTEGER", true), ("ticker_id", "INTEGER", true), ("composed", "INTEGER", true), ("weight", "REAL", true)],
        unique_indexes: &[&["bot_id", "index_external_id", "asset_id"]] }),
    // PLAN-okx-eea D3: the OKX keys of OKX's EEA host.
    ("20261218000001", TableContract { name: "okx_eea_keys", columns: &[("api_key_id", "INTEGER", false)], unique_indexes: &[] }),
];

/// What this build migrates.
/// The 2.x-born columns Rust's migrations drop (D-DROP-USERS-NAME): (version, table, column).
pub const DROPPED_COLUMNS: &[(&str, &str, &str)] = migration_registry::DROPPED_COLUMNS;

pub const REGISTRY: Registry<'static> = Registry { migrations: RUST_MIGRATIONS, tables: RUST_TABLES, retired: RUST_RETIRED };

// (version, table): migration `version` removes `table` (D-B11-9-RETIRED-CONTRACT). Its contracts above stay, for the
// installs between versions. Extend with every migration that renames or drops a Rust table.
const RUST_RETIRED: &[(&str, &str)] = &[
    ("20261117000001", "rust_rails_attempt_acks"), ("20261117000001", "rust_rails_job_acks"), ("20261117000001", "rust_rails_unrecorded"),
    ("20261117000001", "rust_rails_unrecorded_live"), ("20261117000001", "rust_rails_unrecorded_offers"),
    ("20261117000001", "rust_rails_unrecorded_resolutions"), ("20261117000001", "rust_rails_unrecorded_requests"),
    ("20261117000001", "rust_rails_unrecorded_notices"),
];

/// The table the migrator records Rust migrations in, created in the transaction of the first one it applies.
pub const RUST_MIGRATIONS_TABLE: &str = "rust_schema_migrations";
const CREATE_RUST_MIGRATIONS_TABLE: &str =
    "CREATE TABLE IF NOT EXISTS rust_schema_migrations (version TEXT NOT NULL PRIMARY KEY, applied_at TEXT NOT NULL)";
const RUST_MIGRATIONS_CONTRACT: &[TableContract] = &[TableContract {
    name: RUST_MIGRATIONS_TABLE,
    columns: &[("version", "TEXT", true), ("applied_at", "TEXT", true)],
    unique_indexes: &[&["version"]],
}];

/// What a passing check found: the Rust migrations this build has that the install has not applied yet, in order.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub pending_rust: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Paths {
    pub primary: PathBuf,
    pub queue: PathBuf,
}

impl Paths {
    /// The variables config/database.yml reads, with 2.x's production file names as defaults.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, storage_dir: &Path) -> Self {
        let pick = |var: &str, file: &str| {
            env(var)
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| storage_dir.join(file))
        };
        Self {
            primary: pick("DATABASE_PATH", "production.sqlite3"),
            queue: pick("QUEUE_DATABASE_PATH", "production_queue.sqlite3"),
        }
    }

    /// Next to the primary database: the one lock file every engine agrees on.
    pub fn lock_file(&self) -> PathBuf {
        self.primary
            .parent()
            .unwrap_or(Path::new("."))
            .join(".engine.lock")
    }
}

#[derive(Debug)]
pub enum StoreError {
    /// A database file is absent, 0 bytes, or SQLite with nothing in it: no install yet (`run`/`serve` create one).
    Missing { path: PathBuf },
    /// No install yet, but the queue file holds something other than an empty Solid Queue database (jobs, foreign
    /// tables, another database): a new install is not set up over it.
    QueueInTheWay { path: PathBuf },
    /// A database has no schema_migrations table and is not recognised as an install.
    Unrecognised { path: PathBuf },
    /// The primary database lacks migrations required by this build.
    Behind { missing: Vec<String> },
    /// The primary database contains migrations unknown to this build.
    Unsupported { unknown: Vec<String> },
    /// The primary database has both missing and unknown migrations.
    Diverged {
        missing: Vec<String>,
        unknown: Vec<String>,
    },
    /// Tables used by Rust do not satisfy its structural contract.
    Incompatible { problems: Vec<String> },
    /// A pending Rust migration replaces tables this install still has (their rows not yet moved): a command that does
    /// not migrate would read the new names and find nothing (D-B11-9-REPLACEMENT-PENDING).
    ReplacementPending { versions: Vec<String>, tables: Vec<String> },
    /// A Rust migration failed and was rolled back; the ones before it stay applied.
    Migration { version: String, name: String, error: String },
    /// SQLite could not open or inspect a database or configure a connection.
    Sqlite(rusqlite::Error),
    /// A filesystem operation failed.
    Io(std::io::Error),
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}
impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// A table's expected columns as (name, declared type, NOT NULL), and the column lists that need a unique index.
pub struct TableContract {
    pub name: &'static str,
    pub columns: &'static [(&'static str, &'static str, bool)],
    pub unique_indexes: &'static [&'static [&'static str]],
}

// Extend these contracts whenever Rust starts reading or writing another table or column.
// Checked before its rows are read as version strings.
const MIGRATIONS_TABLE: &[TableContract] = &[TableContract {
    name: "schema_migrations",
    columns: &[("version", "varchar", true)],
    unique_indexes: &[],
}];
// Every table and column the engine reads or writes. Extend whenever Rust touches more.
const PRIMARY: &[TableContract] = &[
    TableContract { name: "action_mcp_sessions", columns: &[
        ("id", "varchar", true),
        ("client_capabilities", "json", false),
        ("client_info", "json", false),
        ("consents", "json", true),
        ("created_at", "datetime(6)", true),
        ("ended_at", "datetime(6)", false),
        ("initialized", "boolean", true),
        ("messages_count", "integer", true),
        ("prompt_registry", "json", false),
        ("protocol_version", "varchar", false),
        ("resource_registry", "json", false),
        ("role", "varchar", true),
        ("server_capabilities", "json", false),
        ("server_info", "json", false),
        ("session_data", "json", true),
        ("status", "varchar", true),
        ("tool_registry", "json", false),
        ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[] },
    TableContract { name: "action_mcp_session_messages", columns: &[
        ("id", "integer", true),
        ("created_at", "datetime(6)", true),
        ("direction", "varchar", true),
        ("is_ping", "boolean", true),
        ("jsonrpc_id", "varchar", false),
        ("message_json", "json", false),
        ("message_type", "varchar", true),
        ("request_acknowledged", "boolean", true),
        ("request_cancelled", "boolean", true),
        ("session_id", "varchar", true),
        ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[] },
    TableContract { name: "action_mcp_session_subscriptions", columns: &[
        ("id", "integer", true),
        ("created_at", "datetime(6)", true),
        ("last_notification_at", "datetime(6)", false),
        ("session_id", "varchar", true),
        ("updated_at", "datetime(6)", true),
        ("uri", "varchar", true),
    ], unique_indexes: &[] },
    TableContract { name: "app_configs", columns: &[("key", "varchar", true), ("value", "text", false), ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true)], unique_indexes: &[&["key"]] },
    TableContract { name: "bots", columns: &[
        ("id", "integer", true), ("type", "varchar", false), ("status", "integer", true), ("exchange_id", "bigint", false),
        ("user_id", "bigint", false), ("label", "varchar", false), ("settings", "json", true), ("transient_data", "json", true),
        ("started_at", "datetime", false), ("stopped_at", "datetime", false), ("stop_message_key", "varchar", false),
        ("settings_changed_at", "datetime", false), ("last_end_of_funds_notification", "datetime", false),
        ("label", "varchar", false), ("position", "integer", true),
        ("updated_at", "datetime", true), ("restatement_generation", "integer", true),
    ], unique_indexes: &[] },
    TableContract { name: "transactions", columns: &[
        ("id", "integer", true), ("bot_id", "bigint", false), ("exchange_id", "bigint", true), ("external_id", "varchar", false),
        ("status", "integer", false), ("external_status", "integer", false), ("side", "integer", false), ("order_type", "integer", false),
        ("price", "decimal", false), ("amount", "decimal", false), ("quote_amount", "decimal", false),
        ("amount_exec", "decimal", false), ("quote_amount_exec", "decimal", false), ("base", "varchar", false), ("quote", "varchar", false),
        ("base_asset_id", "integer", false), ("quote_asset_id", "integer", false), ("bot_interval", "varchar", true),
        ("bot_quote_amount", "decimal", true), ("transaction_type", "varchar", true), ("error_messages", "json", true),
        ("created_at", "datetime", true), ("updated_at", "datetime", true), ("run_identity", "json", false),
    ], unique_indexes: &[&["exchange_id", "external_id"]] },
    TableContract { name: "tickers", columns: &[
        ("id", "integer", true), ("exchange_id", "bigint", true), ("ticker", "varchar", true), ("base", "varchar", true),
        ("quote", "varchar", true), ("base_asset_id", "bigint", true), ("quote_asset_id", "bigint", true),
        ("base_decimals", "integer", true), ("quote_decimals", "integer", true), ("price_decimals", "integer", true),
        ("minimum_base_size", "decimal", true), ("minimum_quote_size", "decimal", true),
        ("maximum_base_size", "decimal", false), ("maximum_quote_size", "decimal", false),
        ("trading_enabled", "boolean", true), ("available", "boolean", false),
        ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[&["exchange_id", "base_asset_id", "quote_asset_id"], &["exchange_id", "ticker"]] },
    // The bot pages (src/web/bot) also read an asset's name, colour, market cap and external id, and an exchange's fee and availability.
    TableContract { name: "assets", columns: &[
        ("id", "integer", true), ("external_id", "varchar", true), ("symbol", "varchar", false), ("name", "varchar", false),
        ("category", "varchar", false), ("instrument_type", "varchar", false), ("image_url", "varchar", false), ("color", "varchar", false),
        ("market_cap_rank", "integer", false), ("market_cap", "bigint", false), ("circulating_supply", "decimal(30,8)", false),
        ("url", "varchar", false), ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[&["external_id"]] },
    TableContract { name: "exchanges", columns: &[
        ("id", "integer", true), ("type", "varchar", false), ("name", "varchar", false), ("maker_fee", "varchar", false), ("available", "boolean", false),
    ], unique_indexes: &[] },
    // The reference-data jobs (rust/src/jobs/import.rs) write exchange_assets and indices. `exchange.assets` is also what the
    // venue lists and the order balance rows are written in; staleness::ALPACA_CRYPTO_TICKERS reads updated_at: the catalog
    // sync's own stamp (MarketData.import_tickers!' ExchangeAsset upsert). An index bot's page draws the members of the
    // index it follows (src/web/bot/settings.rs).
    TableContract { name: "exchange_assets", columns: &[
        ("id", "integer", true), ("asset_id", "bigint", true), ("exchange_id", "bigint", true), ("available", "boolean", false),
        ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[&["asset_id", "exchange_id"]] },
    TableContract { name: "indices", columns: &[
        ("id", "integer", true), ("external_id", "varchar", false), ("source", "varchar", false), ("name", "varchar", false),
        ("description", "text", false), ("top_coins", "json", false), ("top_coins_by_exchange", "json", false), ("market_cap", "decimal", false),
        ("available_exchanges", "json", false), ("weights", "json", false), ("weight", "integer", true),
        ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[&["external_id", "source"]] },
    TableContract { name: "api_keys", columns: &[
        ("id", "integer", true), ("user_id", "bigint", true), ("exchange_id", "bigint", true), ("key", "varchar", false),
        ("secret", "varchar", false), ("passphrase", "varchar", false), ("status", "integer", true), ("key_type", "integer", true),
        // The tracker's syncs (src/sync): the ledger's watermark and error, the balances' clock.
        ("last_synced_at", "datetime(6)", false), ("last_sync_error", "varchar", false), ("balances_synced_at", "datetime(6)", false),
        ("updated_at", "datetime", true),
    ], unique_indexes: &[] },
    // What the ledger sync writes (src/sync/ledger.rs). Its dedup also relies on the partial unique index on
    // (user_id, exchange_id, tx_id), which this check cannot name (it lists unconditional indexes only).
    TableContract { name: "account_transactions", columns: &[
        ("id", "integer", true), ("user_id", "integer", true), ("api_key_id", "integer", false), ("exchange_id", "integer", true),
        ("entry_type", "integer", true), ("base_currency", "varchar", true), ("base_amount", "decimal", true),
        ("quote_currency", "varchar", false), ("quote_amount", "decimal", false), ("fee_currency", "varchar", false), ("fee_amount", "decimal", false),
        ("tx_id", "varchar", false), ("group_id", "varchar", false), ("description", "varchar", false), ("transacted_at", "datetime(6)", true),
        ("raw_data", "json", false), ("manual_values", "json", false), ("base_asset_id", "integer", false), ("transaction_id", "integer", false),
        ("linked_transaction_id", "integer", false), ("transfer_link_rejected", "boolean", true),
        ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[&["linked_transaction_id"]] },
    // The web UI's sign-in (src/web/auth.rs) reads and writes the Devise columns; its layouts read the preferences.
    TableContract { name: "users", columns: &[
        ("id", "integer", true), ("wash_sale_enabled", "boolean", false), ("admin", "boolean", true), ("email", "varchar", true),
        ("encrypted_password", "varchar", true), ("locale", "varchar", false), ("time_zone", "varchar", true),
        ("display_currency", "varchar", true), ("hide_balances", "boolean", true), ("confirmed_at", "datetime", false),
        ("failed_attempts", "integer", true), ("locked_at", "datetime(6)", false), ("otp_module", "integer", false),
        ("otp_secret_key", "varchar", false), ("last_otp_at", "datetime", false), ("remember_created_at", "datetime", false),
        ("reset_password_token", "varchar", false), ("reset_password_sent_at", "datetime", false), ("updated_at", "datetime", true), ("tracker_settings", "json", false), ("mcp_settings", "json", false), ("rest_settings", "json", false),
    ], unique_indexes: &[&["email"]] },
    // Doorkeeper's tables and the per-client grant (src/web/oauth.rs, consent.rs, bearer.rs): written as Doorkeeper writes them.
    TableContract { name: "oauth_applications", columns: &[
        ("id", "integer", true), ("uid", "varchar", true), ("name", "varchar", true), ("secret", "varchar", false), ("redirect_uri", "text", false),
        ("scopes", "varchar", true), ("confidential", "boolean", true), ("personal_access_token", "boolean", true),
        ("personal_owner_id", "integer", false), ("registration_access_token", "varchar", false), ("token_endpoint_auth_method", "varchar", false), ("grant_types", "varchar", false),
        ("response_types", "varchar", false), ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[&["uid"]] },
    TableContract { name: "oauth_access_grants", columns: &[
        ("id", "integer", true), ("application_id", "integer", true), ("resource_owner_id", "integer", true), ("token", "varchar", true),
        ("expires_in", "integer", true), ("redirect_uri", "text", true), ("scopes", "varchar", true), ("code_challenge", "varchar", false),
        ("code_challenge_method", "varchar", false), ("created_at", "datetime(6)", true), ("revoked_at", "datetime(6)", false),
    ], unique_indexes: &[&["token"]] },
    TableContract { name: "oauth_access_tokens", columns: &[
        ("id", "integer", true), ("application_id", "integer", true), ("resource_owner_id", "integer", false), ("token", "varchar", true),
        ("refresh_token", "varchar", false), ("previous_refresh_token", "varchar", true), ("scopes", "varchar", true), ("expires_in", "integer", false),
        ("created_at", "datetime(6)", true), ("revoked_at", "datetime(6)", false),
    ], unique_indexes: &[&["token"], &["refresh_token"]] },
    TableContract { name: "connected_clients", columns: &[
        ("id", "integer", true), ("user_id", "integer", true), ("oauth_application_id", "integer", true), ("mcp_tools", "json", false),
        ("rest_tools", "json", false), ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[&["user_id", "oauth_application_id"]] },
    // The tick reads and writes a basket's members exactly as Bot::Composition::Allocatable does.
    TableContract { name: "bot_index_assets", columns: &[
        ("id", "integer", true), ("bot_id", "integer", true), ("asset_id", "integer", true), ("ticker_id", "integer", true),
        ("target_allocation", "decimal(10,6)", false), ("current_allocation", "decimal(10,6)", false), ("in_index", "boolean", false), ("entered_at", "datetime(6)", false),
        ("exited_at", "datetime(6)", false), ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[&["bot_id", "asset_id"]] },
    // The balance sync writes every column and upserts on the unique index (src/sync/balances.rs); the bots page
    // refuses an account whose navbar would need the tracker ring (src/web/bots.rs).
    TableContract { name: "account_balances", columns: &[
        ("id", "integer", true), ("user_id", "integer", true), ("exchange_id", "integer", true), ("asset_id", "integer", true),
        ("free", "decimal(32,16)", true), ("locked", "decimal(32,16)", true), ("usd_price", "decimal(20,8)", false), ("usd_value", "decimal(20,8)", false),
        ("priced_at", "datetime(6)", false), ("synced_at", "datetime(6)", true), ("created_at", "datetime(6)", true), ("updated_at", "datetime(6)", true),
    ], unique_indexes: &[&["user_id", "exchange_id", "asset_id"]] },
    TableContract { name: "rules", columns: &[("id", "integer", true), ("status", "integer", true)], unique_indexes: &[] },
    TableContract { name: "bot_activity_logs", columns: &[
        ("id", "integer", true), ("bot_id", "integer", true), ("event", "varchar", true), ("level", "integer", true),
        ("details", "json", true), ("message", "varchar", false), ("created_at", "datetime(6)", true),
    ], unique_indexes: &[] },
];
const QUEUE: &[TableContract] = &[
    TableContract { name: "solid_queue_processes", columns: &[("last_heartbeat_at", "datetime(6)", true)], unique_indexes: &[] },
    TableContract { name: "solid_queue_jobs", columns: &[("id", "integer", true), ("class_name", "varchar", true), ("arguments", "text", false), ("finished_at", "datetime(6)", false)], unique_indexes: &[] },
];

fn check_structure(
    c: &Connection,
    contract: &[TableContract],
    problems: &mut Vec<String>,
) -> rusqlite::Result<()> {
    for table in contract {
        let mut statement =
            c.prepare("SELECT name, type, \"notnull\" FROM pragma_table_xinfo(?1)")?;
        let columns = statement
            .query_map([table.name], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for &(name, declared_type, not_null) in table.columns {
            match columns.iter().find(|(column, _, _)| column == name) {
                None => problems.push(format!("{}.{} is missing", table.name, name)),
                Some((_, actual_type, actual_not_null)) => {
                    if !actual_type.eq_ignore_ascii_case(declared_type) {
                        problems.push(format!(
                            "{}.{} has type {actual_type}; expected {declared_type}",
                            table.name, name
                        ));
                    }
                    if *actual_not_null != not_null {
                        let expected = if not_null { "NOT NULL" } else { "nullable" };
                        problems.push(format!("{}.{} must be {expected}", table.name, name));
                    }
                }
            }
        }
        if table.unique_indexes.is_empty() {
            continue;
        }
        // A partial unique index cannot support an unconditional ON CONFLICT column target.
        let mut statement = c.prepare(
            "SELECT name FROM pragma_index_list(?1) WHERE \"unique\" = 1 AND partial = 0",
        )?;
        let indexes = statement
            .query_map([table.name], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut indexed_columns = Vec::new();
        for index in indexes {
            let mut statement =
                c.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")?;
            indexed_columns.push(
                statement
                    .query_map([index], |r| r.get::<_, Option<String>>(0))?
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }
        for required in table.unique_indexes {
            if !indexed_columns.iter().any(|columns| {
                columns
                    .iter()
                    .map(|c| c.as_deref())
                    .eq(required.iter().copied().map(Some))
            }) {
                problems.push(format!(
                    "{} ({}) is missing a unique index",
                    table.name,
                    required.join(", ")
                ));
            }
        }
    }
    Ok(())
}

fn read_only(path: &Path) -> Result<Connection, StoreError> {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(StoreError::Missing {
                path: path.to_path_buf(),
            })
        }
        Err(e) => return Err(e.into()),
        Ok(m) if m.len() == 0 => {
            return Err(StoreError::Missing {
                path: path.to_path_buf(),
            })
        }
        Ok(_) => {}
    }
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // A bootstrap a crash rolled back leaves a SQLite file with nothing in it: no install yet, as an absent file.
    if c.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))? == 0 {
        return Err(StoreError::Missing { path: path.to_path_buf() });
    }
    let recognised: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
        [], |r| r.get(0),
    )?;
    if !recognised {
        return Err(StoreError::Unrecognised {
            path: path.to_path_buf(),
        });
    }
    Ok(c)
}

/// Checks both databases read-only, without creating files or applying migrations.
pub fn check(paths: &Paths) -> Result<Report, StoreError> {
    check_with(paths, &REGISTRY)
}

/// `check` against `registry` (the tests' fixture migrations; everything else uses `REGISTRY`), in stages:
/// 2.x's history, then the structure of the 2.x tables Rust uses, then Rust's history, then each Rust table whose
/// migration is recorded.
pub fn check_with(paths: &Paths, registry: &Registry) -> Result<Report, StoreError> {
    let primary = read_only(&paths.primary)?;
    let queue = read_only(&paths.queue)?;
    let mut problems = Vec::new();
    check_structure(&primary, MIGRATIONS_TABLE, &mut problems)?;

    // Only read migration values if their column is compatible with the expected representation.
    if problems.is_empty() {
        let mut statement = primary.prepare("SELECT version FROM schema_migrations")?;
        let have = statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<BTreeSet<_>, _>>()?;
        let known: BTreeSet<String> = MIGRATIONS.iter().map(|v| v.to_string()).collect();
        let missing: Vec<String> = known.difference(&have).cloned().collect();
        let unknown: Vec<String> = have.difference(&known).cloned().collect();
        match (missing.is_empty(), unknown.is_empty()) {
            (false, true) => return Err(StoreError::Behind { missing }),
            (true, false) => return Err(StoreError::Unsupported { unknown }),
            (false, false) => return Err(StoreError::Diverged { missing, unknown }),
            (true, true) => {}
        }
    }
    check_structure(&primary, PRIMARY, &mut problems)?;
    check_structure(&queue, QUEUE, &mut problems)?;
    if !problems.is_empty() {
        return Err(StoreError::Incompatible { problems });
    }

    let recorded = recorded(&primary)?;
    let known: BTreeSet<&str> = registry.migrations.iter().map(|m| m.version).collect();
    let unknown: Vec<String> = recorded.iter().filter(|v| !known.contains(v.as_str())).cloned().collect();
    if !unknown.is_empty() {
        return Err(StoreError::Unsupported { unknown }); // a newer binary migrated this install
    }
    // D-B11-9-RETIRED-CONTRACT: of each table's recorded contracts and retirements the newest applies: a contract is
    // checked (only it), a retirement means the table is gone. A table with nothing recorded is not checked.
    let mut names = BTreeSet::new();
    for name in registry.tables.iter().map(|(_, t)| t.name).chain(registry.retired.iter().map(|(_, t)| *t)).filter(|t| names.insert(*t)) {
        let contract = registry.tables.iter().filter(|(v, t)| t.name == name && recorded.contains(*v)).max_by_key(|(v, _)| *v);
        let retired = registry.retired.iter().filter(|(v, t)| *t == name && recorded.contains(*v)).map(|(v, _)| *v).max();
        match (contract, retired) {
            (Some((version, table)), r) if r.is_none_or(|r| *version > r) => check_structure(&primary, std::slice::from_ref(table), &mut problems)?,
            (_, Some(r)) => {
                let present: bool = primary.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)", [name], |row| row.get(0))?;
                if present { problems.push(format!("{name} should be gone (retired by {r})")); }
            }
            _ => {}
        }
    }
    if !problems.is_empty() {
        return Err(StoreError::Incompatible { problems });
    }
    let pending_rust = registry.migrations.iter().filter(|m| !recorded.contains(m.version)).map(|m| m.version.to_string()).collect();
    Ok(Report { pending_rust })
}

/// The Rust migrations recorded in `c`: none while rust_schema_migrations does not exist.
fn recorded(c: &Connection) -> Result<BTreeSet<String>, StoreError> {
    let exists: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [RUST_MIGRATIONS_TABLE], |r| r.get(0))?;
    if !exists {
        return Ok(BTreeSet::new());
    }
    let mut problems = Vec::new();
    check_structure(c, RUST_MIGRATIONS_CONTRACT, &mut problems)?;
    if !problems.is_empty() {
        return Err(StoreError::Incompatible { problems });
    }
    let mut statement = c.prepare("SELECT version FROM rust_schema_migrations")?;
    let versions = statement.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<BTreeSet<_>, _>>()?;
    Ok(versions)
}

/// Applies this build's pending Rust migrations, in version order, and returns the versions applied. Only `run` and
/// `serve` call it, once, holding the engine lock and before they open any writable connection.
pub fn migrate(paths: &Paths, lock: &EngineLock) -> Result<Vec<String>, StoreError> {
    migrate_with(paths, lock, &REGISTRY)
}

/// D-DROP-USERS-NAME timing: `migrate` for an install this engine may not own yet (`owned` false: the lease is not
/// Rust's). A pending column drop (DROPPED_COLUMNS) is left pending, so a takeover that is refused, or a start that stops
/// before its claim, leaves 2.x every column it reads; the claim's start applies it right after the claim
/// (`migrate`). Every other migration, later-numbered ones included, applies as usual.
pub fn migrate_unowned(paths: &Paths, lock: &EngineLock, owned: bool) -> Result<Vec<String>, StoreError> {
    if owned { return migrate(paths, lock) }
    let pending = check(paths)?.pending_rust;
    let deferred = |v: &str| DROPPED_COLUMNS.iter().any(|(d, _, _)| *d == v) && pending.iter().any(|p| p == v);
    let now: Vec<Migration> = REGISTRY.migrations.iter().copied().filter(|m| !deferred(m.version)).collect();
    migrate_with(paths, lock, &Registry { migrations: &now, tables: REGISTRY.tables, retired: REGISTRY.retired })
}

/// `migrate` with `registry`'s migrations (see `check_with`). Each migration commits on its own; a failure stops here
/// with nothing of it left, and the next start resumes at it.
pub fn migrate_with(paths: &Paths, _lock: &EngineLock, registry: &Registry) -> Result<Vec<String>, StoreError> {
    if check_with(paths, registry)?.pending_rust.is_empty() {
        return Ok(Vec::new());
    }
    let c = Connection::open_with_flags(&paths.primary, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    configure(&c)?;
    let applied = apply(&c, registry)?;
    drop(c);
    let left = check_with(paths, registry)?.pending_rust;
    if !left.is_empty() {
        return Err(StoreError::Incompatible { problems: vec![format!("Rust migrations still pending after migrating: {}", left.join(", "))] });
    }
    Ok(applied)
}

/// Applies every migration of `registry` that `c` has not recorded, each in its own BEGIN IMMEDIATE transaction with
/// its record. A file that ends its transaction itself (COMMIT/END) is rolled back and refused.
fn apply(c: &Connection, registry: &Registry) -> Result<Vec<String>, StoreError> {
    crate::sync::balance_store::drop_fallback(c)?;
    let done = recorded(c)?;
    let mut applied = Vec::new();
    for m in registry.migrations.iter().filter(|m| !done.contains(m.version)) {
        let run = || -> Result<(), String> {
            let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
            tx.execute_batch(CREATE_RUST_MIGRATIONS_TABLE).map_err(|e| e.to_string())?;
            let others = || not_rust(&tx, registry).map_err(|e| e.to_string());
            let before = others()?;
            tx.commit_hook(Some(|| true)); // a COMMIT inside the file becomes a ROLLBACK
            let ran = tx.execute_batch(m.sql);
            tx.commit_hook(None::<fn() -> bool>);
            ran.map_err(|e| e.to_string())?;
            // D-B11-9-DROP-OWN-TABLE at run time, whatever the build's scan read: every table no Rust contract names
            // (2.x-born) is still there as it was.
            let after = others()?;
            // D-DROP-USERS-NAME: a listed column drop changes its table's SQL exactly as that statement does on a copy.
            let before = match migration_registry::column_drop(m.version, m.sql) {
                Some(listed) => { let (table, column) = listed?; expected_after_drop(before, table, column).map_err(|e| e.to_string())? }
                None => before,
            };
            if let Some((name, _)) = before.iter().find(|t| !after.contains(t)) {
                return Err(format!("it dropped or rebuilt {name}, which is not a Rust table; it was rolled back"));
            }
            // Tests (debug builds): this migration's body fails inside its own transaction (PLAN-B6 r3.5).
            #[cfg(debug_assertions)]
            if std::env::var("DELTABADGER_TEST_FAIL_MIGRATION").is_ok_and(|v| v == m.version) {
                return Err("failed on purpose (DELTABADGER_TEST_FAIL_MIGRATION)".into());
            }
            if tx.is_autocommit() {
                return Err("the file ended its transaction (COMMIT or END); it was rolled back".into());
            }
            tx.execute("INSERT INTO rust_schema_migrations (version, applied_at) VALUES (?1, ?2)",
                       [m.version, &crate::codec::format_time(chrono::Utc::now())]).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())
        };
        run().map_err(|error| StoreError::Migration { version: m.version.into(), name: m.name.into(), error })?;
        mark_changed();
        applied.push(m.version.to_string());
        #[cfg(debug_assertions)]
        if applied.len() == 1 { abort_point("mid-migrate"); }
    }
    Ok(applied)
}

/// `before` with `table`'s SQL as `ALTER TABLE <table> DROP COLUMN <column>` leaves it, run on an in-memory copy of
/// that table alone: what a listed column drop (migration_registry::DROPPED_COLUMNS) must leave and nothing else.
fn expected_after_drop(mut before: Vec<(String, String)>, table: &str, column: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let Some(entry) = before.iter_mut().find(|(name, _)| name == table) else { return Ok(before) }; // the run fails on its own
    let m = Connection::open_in_memory()?;
    m.execute_batch(&entry.1)?;
    m.execute_batch(&format!("ALTER TABLE \"{table}\" DROP COLUMN \"{column}\""))?;
    entry.1 = m.query_row("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |r| r.get(0))?;
    Ok(before)
}

/// (name, sql) of every table in `c` that `registry` does not own.
fn not_rust(c: &Connection, registry: &Registry) -> rusqlite::Result<Vec<(String, String)>> {
    let owned = registry.owned_tables();
    let mut s = c.prepare("SELECT name, coalesce(sql, '') FROM sqlite_master WHERE type = 'table' ORDER BY name")?;
    let all = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
    Ok(all.into_iter().filter(|(name, _)| !owned.contains(&name.as_str())).collect())
}

/// For the tests: Rust-side fixtures brought up to date the way startup migrates (the same code, without the lock),
/// and fixture migration directories loaded as build.rs loads rust/migrations.
#[doc(hidden)]
pub mod test_support {
    use super::*;

    /// `seed` from the seed bundle `gz` instead of the embedded one (tests/seeds.rs: the bundle frozen with 2.x's answer).
    pub fn seed_bundle(c: &Connection, cipher: &crate::crypto::Cipher, env: &dyn Fn(&str) -> Option<String>, now: chrono::DateTime<chrono::Utc>, gz: &[u8]) -> Result<(), String> {
        seed_from(c, cipher, env, now, gz)
    }

    /// Whether the seed bundle `gz` carries the file `path`.
    pub fn bundle_has(gz: &[u8], path: &str) -> bool { bundle_files(gz).is_ok_and(|files| files.contains_key(path)) }

    /// Applies `REGISTRY`'s pending migrations to a fixture's primary database.
    pub fn migrate(c: &Connection) -> Result<Vec<String>, StoreError> {
        apply(c, &REGISTRY)
    }

    /// Each (version, table, a hop table: created earlier in the same file) that `migrations` drop, in order, read as
    /// the build reads them (D-B11-9-DROP-OWN-TABLE), or the build's refusal.
    pub fn drops(migrations: &[Migration]) -> Result<Vec<(String, String, bool)>, String> {
        let mut created = BTreeSet::new();
        let mut out = Vec::new();
        for m in migrations {
            if let Some(listed) = migration_registry::column_drop(m.version, m.sql) { listed.map_err(|e| format!("{}: {e}", m.version))?; continue; }
            for (table, hop) in migration_registry::check_tables(m.sql, &mut created).map_err(|e| format!("{}: {e}", m.version))? {
                out.push((m.version.to_string(), table, hop));
            }
        }
        Ok(out)
    }

    /// (version, name, sql) of each migration in `dir`, or the build's own refusal of it.
    pub fn load(dir: &Path) -> Result<Vec<(String, String, String)>, String> {
        let v2: Vec<String> = MIGRATIONS.iter().map(|v| v.to_string()).collect();
        migration_registry::load(dir, &v2)?.into_iter()
            .map(|(version, name, path)| std::fs::read_to_string(&path).map(|sql| (version, name, sql)).map_err(|e| e.to_string()))
            .collect()
    }
}

/// The schema of a 2.x-built primary (2.x's schema as 2.x loads it), replayed: every
/// `sqlite_master` statement in 2.x's order, its `sqlite_sequence` rows, the 123 frozen `schema_migrations` rows
/// (schema/v2_versions.txt) and `ar_internal_metadata` `environment = production`. 2.x's `schema_sha1` row is not
/// written: nothing reads it in production (divergence D-BOOT-NO-SCHEMA-SHA1). Generated and proved equal to 2.x by
/// tests/schema_baseline.rs; Rust migrations then run on top as on any 2.x install.
const BASELINE: &str = include_str!("../schema/baseline.sql");
/// The same for the queue database, with its own `schema_migrations`/`ar_internal_metadata` rows.
const QUEUE_BASELINE: &str = include_str!("../schema/queue_baseline.sql");

/// Creates a fresh primary's schema (`BASELINE`) on an empty database, in its own transaction (tests build installs
/// with it; `bootstrap` writes the same baseline inside its own).
pub fn create_schema(primary: &Connection) -> rusqlite::Result<()> {
    create(primary, write_baseline)
}

/// Creates a fresh queue database's schema (`QUEUE_BASELINE`) on an empty database: the queue file `bootstrap` creates.
pub fn create_queue_schema(queue: &Connection) -> rusqlite::Result<()> {
    create(queue, |c| c.execute_batch(QUEUE_BASELINE))
}

/// WAL first (2.x 8's default, persistent in the file; it can't change inside a transaction), then the whole file in
/// one BEGIN IMMEDIATE: a failure leaves the database empty.
fn create(c: &Connection, write: impl FnOnce(&Connection) -> rusqlite::Result<()>) -> rusqlite::Result<()> {
    c.execute_batch("PRAGMA journal_mode=WAL")?;
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    write(&tx)?;
    tx.commit()
}

/// `BASELINE` on the caller's transaction, in two batches split at a statement end, so a debug build can die between them.
fn write_baseline(c: &Connection) -> rusqlite::Result<()> {
    let half = BASELINE.len() / 2;
    let cut = BASELINE[half..].find(";\n").map_or(BASELINE.len(), |i| half + i + 2);
    c.execute_batch(&BASELINE[..cut])?;
    #[cfg(debug_assertions)]
    abort_point("mid-baseline");
    c.execute_batch(&BASELINE[cut..])
}

/// Debug builds only (PLAN-B1 r1.7): `DELTABADGER_TEST_ABORT=<step>` kills the process at that step, so tests/bootstrap.rs
/// proves each crash by real process death. Steps: after-queue, after-wal, mid-baseline, mid-seed, before-commit,
/// after-commit, mid-migrate, mid-backup, after-queue-commit (handover: the claim committed, 2.x's rows still queued), and
/// after-claim (where the tests stop a restart). Release builds have none.
#[cfg(debug_assertions)]
pub fn abort_point(step: &str) {
    if std::env::var("DELTABADGER_TEST_ABORT").is_ok_and(|s| s == step) { std::process::abort() }
}

/// Whether `q` is exactly an empty Solid Queue database as `create_queue_schema` leaves it: the same objects, and no row
/// but the baseline's own (ar_internal_metadata compared without its stamps).
fn is_empty_queue(q: &Connection) -> rusqlite::Result<bool> {
    fn contents(c: &Connection) -> rusqlite::Result<Vec<(String, Vec<Vec<rusqlite::types::Value>>)>> {
        let rows = |sql: &str| -> rusqlite::Result<Vec<Vec<rusqlite::types::Value>>> {
            let mut st = c.prepare(sql)?;
            let n = st.column_count();
            let rows = st.query_map([], |r| (0..n).map(|i| r.get(i)).collect())?.collect();
            rows
        };
        let mut out = vec![("sqlite_master".to_string(), rows("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name")?)];
        let tables: Vec<String> = c.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?
            .query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        for t in tables {
            let columns = if t == "ar_internal_metadata" { "key, value" } else { "*" };
            out.push((t.clone(), rows(&format!("SELECT {columns} FROM \"{}\" ORDER BY rowid", t.replace('"', "\"\"")))?));
        }
        Ok(out)
    }
    let fresh = Connection::open_in_memory()?;
    fresh.execute_batch(QUEUE_BASELINE)?;
    Ok(contents(q)? == contents(&fresh)?)
}

/// `run` and `serve` only, holding the engine lock, before `migrate` (PLAN-B1 §6, r6.1): creates a 3.0 install when the
/// primary is absent, 0 bytes, or SQLite with nothing in it, and returns whether it did. Any other primary is left to
/// `migrate`/`open` as before (a non-SQLite file and one without schema_migrations are refused there, untouched).
/// - The queue first, in its own transaction: created when absent or empty; reused when it is exactly an empty Solid
///   Queue database (a crash between the two files); anything else refuses before either file is written.
/// - Then the primary: WAL, then one BEGIN IMMEDIATE with the baseline, 2.x's seeds (D-BOOT-SEED-ONCE: only here, on an
///   empty file, never on an existing install, unlike the entrypoint's `Asset.count == 0` re-seed), and the ownership
///   rows (lease::begin_created). A crash before COMMIT leaves an empty file, bootstrapped again at the next start.
/// - Cache and cable are never created (D-BOOT-NO-CACHE-CABLE). Errors name the file.
pub fn bootstrap(paths: &Paths, lock: &EngineLock, cipher: &crate::crypto::Cipher, env: &dyn Fn(&str) -> Option<String>,
                 version: &str, now: chrono::DateTime<chrono::Utc>) -> Result<bool, StoreError> {
    match read_only(&paths.primary) {
        Err(StoreError::Missing { .. }) => {}
        Err(e) => return Err(e),
        Ok(_) => return Ok(false),
    }
    let create_queue = match read_only(&paths.queue) {
        Err(StoreError::Missing { .. }) => true,
        Ok(q) if is_empty_queue(&q)? => false,
        Ok(_) | Err(StoreError::Unrecognised { .. }) => return Err(StoreError::QueueInTheWay { path: paths.queue.clone() }),
        Err(e) => return Err(e),
    };
    let at = |path: &Path, e: &dyn std::fmt::Debug| StoreError::Io(std::io::Error::other(format!("{}: {e:?}", path.display())));
    let create = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
    if create_queue {
        let q = Connection::open_with_flags(&paths.queue, create).map_err(|e| at(&paths.queue, &e))?;
        create_queue_schema(&q).map_err(|e| at(&paths.queue, &e))?;
        mark_changed();
    }
    #[cfg(debug_assertions)]
    abort_point("after-queue");
    let fail = |e: &dyn std::fmt::Debug| at(&paths.primary, e);
    let c = Connection::open_with_flags(&paths.primary, create).map_err(|e| fail(&e))?;
    c.execute_batch("PRAGMA journal_mode=WAL").map_err(|e| fail(&e))?;
    #[cfg(debug_assertions)]
    abort_point("after-wal");
    configure(&c).map_err(|e| fail(&e))?;
    let tx = rusqlite::Transaction::new_unchecked(&c, rusqlite::TransactionBehavior::Immediate).map_err(|e| fail(&e))?;
    write_baseline(&tx).map_err(|e| fail(&e))?;
    seed(&tx, cipher, env, now).map_err(|e| fail(&e))?;
    crate::lease::begin_created(lock, &tx, cipher, version, now).map_err(|e| fail(&e))?;
    #[cfg(debug_assertions)]
    abort_point("before-commit");
    tx.commit().map_err(|e| fail(&e))?;
    mark_changed();
    Ok(true)
}

/// The reference data a fresh install is seeded with: one gzip of assets.json and every tickers/*.json, keyed by that
/// path, each file's text verbatim (first generated from 2.x's db/seed_data; the release refreshes it). No indices: a fresh
/// install's indices come only from its provider's first sync (an `indices.json` in a bundle is not read).
/// tests/seeds.rs checks its shape and floors.
const SEED_DATA: &[u8] = include_bytes!("../seed/seed_data.json.gz");

/// The exchanges only this engine knows (PLAN-okx D12/A7): 2.x cannot load a row of an unknown type, so every claim inserts
/// them (`ensure_rust_only_exchanges`) and a handback removes them (`engine::handover`). A real broker is listed here in every
/// build from its first commit, `released: false` until it ships: a release build that does not know the type could neither
/// refuse an install that uses it nor take its row out at a handback. Only the test broker is a debug build's alone.
pub const RUST_ONLY_EXCHANGES: &[RustOnly] = &[
    RustOnly { exchange_type: "Exchanges::Okx", name: "OKX", maker_fee: "0.08", taker_fee: "0.1", released: true },
    #[cfg(debug_assertions)]
    RustOnly { exchange_type: crate::venue::registry::TEST_BROKER.exchange_type, name: crate::venue::registry::TEST_BROKER.name, maker_fee: "0", taker_fee: "0", released: false },
];

pub struct RustOnly {
    pub exchange_type: &'static str,
    pub name: &'static str,
    pub maker_fee: &'static str,
    pub taker_fee: &'static str,
    /// The release gate: an unreleased exchange has no row in `exchanges`, and every list, key route, job and API starts from
    /// that row. A start removes an unused row left by an open gate and refuses a used one (`engine::handover`).
    pub released: bool,
}

/// `DELTABADGER_UNRELEASED_EXCHANGES=1` opens the release gate, in a debug build only: a release build never reads it.
pub fn unreleased_exchanges_open(env: &dyn Fn(&str) -> Option<String>) -> bool {
    cfg!(debug_assertions) && env("DELTABADGER_UNRELEASED_EXCHANGES").as_deref() == Some("1")
}

/// Each Rust-only exchange's row, once: in a fresh install's seed and in the claim's transaction (an upgrade's first start, and
/// a reclaim after a handback). `open`: the unreleased ones too (`unreleased_exchanges_open`).
pub fn ensure_rust_only_exchanges(c: &Connection, open: bool, now: chrono::DateTime<chrono::Utc>) -> rusqlite::Result<()> {
    let t = crate::codec::format_time(now);
    for x in RUST_ONLY_EXCHANGES.iter().filter(|x| x.released || open) {
        c.execute("INSERT INTO exchanges (type, name, maker_fee, taker_fee, created_at, updated_at) SELECT ?1, ?2, ?3, ?4, ?5, ?5 \
                   WHERE NOT EXISTS (SELECT 1 FROM exchanges WHERE type = ?1)", (x.exchange_type, x.name, x.maker_fee, x.taker_fee, &t))?;
    }
    Ok(())
}

/// 2.x's seeds' exchanges but Interactive Brokers (`engine::retired`), in its order: (type, name, maker_fee, taker_fee). The Rust-only
/// ones follow (`ensure_rust_only_exchanges`; a fresh install has no 2.x to hand back to).
const EXCHANGES: [(&str, &str, &str, &str); 14] = [
    ("Exchanges::Binance", "Binance", "0.1", "0.1"), ("Exchanges::BinanceUs", "Binance.US", "0.0", "0.01"),
    ("Exchanges::Kraken", "Kraken", "0.25", "0.4"), ("Exchanges::Coinbase", "Coinbase", "0.6", "1.2"),
    ("Exchanges::Bitget", "Bitget", "0.1", "0.1"), ("Exchanges::Kucoin", "KuCoin", "0.1", "0.1"),
    ("Exchanges::Bybit", "Bybit", "0.1", "0.1"), ("Exchanges::Mexc", "MEXC", "0.0", "0.05"),
    ("Exchanges::Gemini", "Gemini", "0.2", "0.4"), ("Exchanges::Bitvavo", "Bitvavo", "0.15", "0.25"),
    ("Exchanges::Hyperliquid", "Hyperliquid", "0.01", "0.035"), ("Exchanges::Bingx", "BingX", "0.1", "0.1"),
    ("Exchanges::Bitrue", "Bitrue", "0.1", "0.1"), ("Exchanges::Alpaca", "Alpaca", "0.0", "0.0"),
];

/// The seed bundle's files, by path in byte order (2.x's sorted glob: binance.json before binance_us.json).
pub fn seed_files() -> Result<std::collections::BTreeMap<String, serde_json::Value>, String> { bundle_files(SEED_DATA) }

/// A seed bundle's files (`seed_files`), from its gzip.
fn bundle_files(gz: &[u8]) -> Result<std::collections::BTreeMap<String, serde_json::Value>, String> {
    use std::io::Read;
    let mut json = Vec::new();
    flate2::read::GzDecoder::new(gz).read_to_end(&mut json).map_err(|e| format!("seed bundle: {e}"))?;
    serde_json::from_slice(&json).map_err(|e| format!("seed bundle: {e}"))
}

/// 2.x's seed load on a fresh primary, in the transaction the caller holds (no BEGIN, no
/// pacing, no guard): the exchanges, then MarketData.import_assets! (upserts, instrument types, Asset.mark_tokenized!,
/// as 2.x runs them), import_tickers! per ticker file whose stem is an available exchange's name_id
/// (a file without one is skipped), each planned on this connection right before its write; then the two app_configs
/// defaults. Every stamp is `now`. No user, nothing enqueued.
pub fn seed(c: &Connection, cipher: &crate::crypto::Cipher, env: &dyn Fn(&str) -> Option<String>, now: chrono::DateTime<chrono::Utc>) -> Result<(), String> {
    seed_from(c, cipher, env, now, SEED_DATA)
}

/// `seed` from the bundle `gz` (`SEED_DATA` in an install; a frozen one in tests/seeds.rs).
fn seed_from(c: &Connection, cipher: &crate::crypto::Cipher, env: &dyn Fn(&str) -> Option<String>, now: chrono::DateTime<chrono::Utc>, gz: &[u8]) -> Result<(), String> {
    use crate::jobs::import;
    let sql = |e: rusqlite::Error| format!("seed: {e}");
    let t = crate::codec::format_time(now);
    // find_or_create_by!(name:).update!(fees): on an empty table, one row per exchange, both stamps the same instant.
    for (ty, name, maker, taker) in EXCHANGES {
        c.execute("INSERT INTO exchanges (type, name, maker_fee, taker_fee, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                  (ty, name, maker, taker, &t)).map_err(sql)?;
    }
    ensure_rust_only_exchanges(c, unreleased_exchanges_open(env), now).map_err(sql)?;
    let files = bundle_files(gz)?;
    let data = |path: &str| files.get(path).map(|f| &f["data"]).and_then(|d| d.as_array()).map_or(&[][..], |a| a.as_slice());
    // `return if assets_data.blank?`. No public URL: the bundle carries no logo_url (tests/seeds.rs holds it to that).
    let assets = data("assets.json");
    if !assets.is_empty() {
        import::write_assets(c, import::plan_assets(assets, "")?, now)?;
        #[cfg(debug_assertions)]
        abort_point("mid-seed");
        import::write_tokenized(c)?;
    }
    let mut s = c.prepare("SELECT id, type FROM exchanges WHERE available = 1 ORDER BY id").map_err(sql)?;
    let venues: Vec<(i64, String)> = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(sql)?.collect::<Result<_, _>>().map_err(sql)?;
    for (path, _) in files.iter().filter(|(p, _)| p.starts_with("tickers/")) {
        let stem = path.trim_start_matches("tickers/").trim_end_matches(".json");
        let Some((id, _)) = venues.iter().find(|(_, ty)| crate::jobs::reference::name_id(ty) == stem) else { continue };
        let plan = import::plan_tickers(c, *id, data(path), None)?;
        import::write_tickers(c, *id, plan, now)?;
    }
    // `ENV[...].present?` and a blank provider (always blank on a fresh install, checked as 2.x checks it).
    let present = |key: &str| env(key).is_some_and(|v| !v.trim().is_empty());
    for (var, key, value) in [("SMTP_ADDRESS", "smtp_provider", "env_smtp"), ("MARKET_DATA_URL", "market_data_provider", "deltabadger")] {
        if present(var) && crate::app_config::get(c, cipher, key)?.is_none_or(|v| v.trim().is_empty()) {
            crate::app_config::set(c, cipher, key, value, now)?;
        }
    }
    Ok(())
}

pub struct Opened {
    pub primary: Connection,
    pub queue: Connection,
}

/// `check` as `open` runs it: also refused while a pending migration replaces a table the install still has
/// (D-B11-9-REPLACEMENT-PENDING), so a command that does not migrate never reads the new names over the old rows. A 2.x
/// install never has such a table; `run`, `serve` and `resolve-withdrawal` migrate before they open.
pub fn check_open_with(paths: &Paths, registry: &Registry) -> Result<Report, StoreError> {
    let report = check_with(paths, registry)?;
    if !report.pending_rust.is_empty() {
        let (versions, tables) = registry.replaced_now(&read_only(&paths.primary)?, &report.pending_rust)?;
        if !tables.is_empty() { return Err(StoreError::ReplacementPending { versions, tables }); }
    }
    Ok(report)
}

/// Opens an install for writes only after both databases pass the read-only check (`check_open_with`).
pub fn open(paths: &Paths) -> Result<Opened, StoreError> {
    open_with(paths, &REGISTRY)
}

/// `open` against `registry` (see `check_with`).
pub fn open_with(paths: &Paths, registry: &Registry) -> Result<Opened, StoreError> {
    check_open_with(paths, registry)?;
    let primary = Connection::open_with_flags(&paths.primary, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let queue = Connection::open_with_flags(&paths.queue, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    configure(&primary)?;
    configure(&queue)?;
    Ok(Opened { primary, queue })
}

/// `check`'s copy of an install that passed `check` (PLAN-B2 r1.9): both databases copied into memory, each in one
/// backup step (one read transaction: a consistent snapshot, WAL included). The files are only read; no file is created.
pub fn copy_in_memory(paths: &Paths) -> Result<Opened, StoreError> {
    let copy = |path: &Path| -> Result<Connection, StoreError> {
        let from = read_only(path)?;
        let mut to = Connection::open_in_memory()?;
        // -1: every page in one step, so one read transaction (run_to_completion steps by a positive page count).
        let step = rusqlite::backup::Backup::new(&from, &mut to)?.step(-1)?;
        if step != rusqlite::backup::StepResult::Done {
            return Err(StoreError::Io(std::io::Error::other(format!("{}: could not copy it ({step:?})", path.display()))));
        }
        configure(&to)?;
        Ok(to)
    };
    Ok(Opened { primary: copy(&paths.primary)?, queue: copy(&paths.queue)? })
}

static CHANGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this process has changed the install yet (PLAN-B6 r2.4, r3.7): a bootstrap's queue or commit, a backup made, a
/// Rust migration applied, or `identity::initialize` committing a reset. A start refused before any of them changed nothing.
pub fn changed() -> bool { CHANGED.load(std::sync::atomic::Ordering::SeqCst) }

/// Records a committed startup write (`changed`).
pub fn mark_changed() { CHANGED.store(true, std::sync::atomic::Ordering::SeqCst) }

/// The copy before a takeover from 2.x (`backup`).
pub const TAKEOVER_COPY: &str = "pre-3.0-";
/// The copy before a desktop update migrates the data (PLAN-B7 §4).
pub const UPDATE_COPY: &str = "before-update-";

/// Whether `backup_as` has left a complete copy of either kind in `backups_dir`.
pub fn has_backup(paths: &Paths) -> bool {
    std::fs::read_dir(backups_dir(paths)).is_ok_and(|d| d.flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        [TAKEOVER_COPY, UPDATE_COPY].iter().any(|p| name.starts_with(p)) && !name.ends_with(".partial")
    }))
}

/// Where `backup` keeps its copies: `backups/` next to the primary.
pub fn backups_dir(paths: &Paths) -> PathBuf {
    paths.primary.parent().unwrap_or(Path::new(".")).join("backups")
}

/// What `backup` left: a new complete copy, or the newest one, which already holds this state.
#[derive(Debug, PartialEq)]
pub enum Backup { Made(PathBuf), Unchanged(PathBuf) }

/// Why `backup` made no copy, sorted for what the user can do about it.
#[derive(Debug, PartialEq)]
pub enum BackupError {
    /// Both databases have this file name, or one is named `digest`: one folder can't hold both copies and the digest.
    SameName(String),
    DiskFull,
    NotWritable,
    /// Anything else, in the system's words.
    Other(String),
}

impl BackupError {
    fn io(path: &Path, e: std::io::Error) -> Self {
        use std::io::ErrorKind::*;
        match e.kind() {
            StorageFull | QuotaExceeded => Self::DiskFull,
            PermissionDenied | ReadOnlyFilesystem => Self::NotWritable,
            _ => Self::Other(format!("{}: {e}", path.display())),
        }
    }

    fn sqlite(path: &Path, e: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode::*;
        match e.sqlite_error_code() {
            Some(DiskFull) => Self::DiskFull,
            Some(ReadOnly | PermissionDenied | CannotOpen) => Self::NotWritable,
            _ => Self::Other(format!("{}: {e}", path.display())),
        }
    }
}

/// A copy of the primary and the queue (PLAN-B2 r3.4, §5), for the user's way back to the state the install was in; the
/// caller holds the engine lock and nothing has written yet. Each file in one backup step (one read transaction, WAL
/// included), under its own name, into `backups/pre-3.0-<UTC>.partial/`; then a `digest` (`shasum -a 256 -c` format) of
/// both. When the newest complete copy holds this state (its digest and its files, rehashed, both equal) the partial copy
/// is deleted (one copy per distinct state); otherwise the digest is written, everything fsynced, and the folder renamed
/// to `pre-3.0-<UTC>/`. Copies are never replaced or deleted. A `.partial` left by a crash is deleted first; one this call
/// made is deleted on its error. Cache and cable are not copied. The error says what the user can do about it (BackupError).
pub fn backup(paths: &Paths, now: chrono::DateTime<chrono::Utc>) -> Result<Backup, BackupError> {
    backup_as(paths, TAKEOVER_COPY, now)
}

/// `backup` under `prefix` (`TAKEOVER_COPY` or `UPDATE_COPY`): the same copy, named `<prefix><UTC>`, compared only with
/// the newest copy of its own kind. Neither kind is ever deleted (PLAN-B7 r2.5).
pub fn backup_as(paths: &Paths, prefix: &str, now: chrono::DateTime<chrono::Utc>) -> Result<Backup, BackupError> {
    use sha2::Digest;
    const STAMP: &str = "%Y%m%dT%H%M%S%.6fZ";
    let dir = backups_dir(paths);
    let io = BackupError::io;
    let names: Vec<String> = [&paths.primary, &paths.queue].iter()
        .map(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()).ok_or_else(|| BackupError::Other(format!("{}: no file name", p.display()))))
        .collect::<Result<_, _>>()?;
    // One folder holds both copies and the digest under their own names: two of them alike would overwrite one another.
    if names[0] == names[1] || names.iter().any(|n| n == "digest") {
        return Err(BackupError::SameName(if names[0] == names[1] { names[0].clone() } else { "digest".into() }));
    }
    std::fs::create_dir_all(&dir).map_err(|e| io(&dir, e))?;
    let mut complete = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| io(&dir, e))? {
        let name = entry.map_err(|e| io(&dir, e))?.file_name().to_string_lossy().into_owned();
        if !name.starts_with(prefix) { continue }
        if name.ends_with(".partial") { std::fs::remove_dir_all(dir.join(&name)).map_err(|e| io(&dir.join(&name), e))?; } else { complete.push(name) }
    }
    let newest = complete.into_iter().max();
    // Microseconds, after a lock that serialises starts: no two starts share a name. A clock set back still names the copy
    // after the newest one (1 µs later), so "newest" stays the last one made and names keep one length.
    let after_newest = newest.as_deref().and_then(|n| n.strip_prefix(prefix))
        .and_then(|t| chrono::NaiveDateTime::parse_from_str(t, STAMP).ok()).map(|t| t.and_utc() + chrono::Duration::microseconds(1));
    let name = format!("{prefix}{}", after_newest.map_or(now, |t| t.max(now)).format(STAMP));
    let digest_of = |folder: &Path| -> Result<String, BackupError> {
        names.iter().map(|n| {
            let file = folder.join(n);
            let mut hash = sha2::Sha256::new();
            std::io::copy(&mut std::fs::File::open(&file).map_err(|e| io(&file, e))?, &mut hash).map_err(|e| io(&file, e))?;
            Ok(format!("{}  {n}\n", hex::encode(hash.finalize())))
        }).collect()
    };
    // ponytail: Windows can't open a folder to fsync it (std has no FILE_FLAG_BACKUP_SEMANTICS); there the files are
    // synced and the folders are left to NTFS's own journal. Add a Windows-specific folder flush if B7 needs one.
    // Windows' FlushFileBuffers needs a handle with write access (D-BACKUP-WINDOWS-SYNC): opened without truncating,
    // nothing written. Unix fsyncs a read-only handle.
    let sync = |p: &Path| if cfg!(not(unix)) && p.is_dir() { Ok(()) } else {
        std::fs::OpenOptions::new().read(true).write(cfg!(windows)).open(p).and_then(|f| f.sync_all()).map_err(|e| io(p, e)) };
    let partial = dir.join(format!("{name}.partial"));
    std::fs::create_dir(&partial).map_err(|e| io(&partial, e))?;
    let made = (|| -> Result<Backup, BackupError> {
        for (from, n) in [&paths.primary, &paths.queue].into_iter().zip(&names) {
            let to = partial.join(n);
            let source = read_only(from).map_err(|e| BackupError::Other(format!("{}: {e:?}", from.display())))?;
            let mut target = Connection::open(&to).map_err(|e| BackupError::sqlite(&to, e))?;
            let step = rusqlite::backup::Backup::new(&source, &mut target).and_then(|b| b.step(-1)).map_err(|e| BackupError::sqlite(&to, e))?;
            if step != rusqlite::backup::StepResult::Done { return Err(BackupError::Other(format!("{}: could not copy it ({step:?})", from.display()))) }
            target.close().map_err(|(_, e)| BackupError::sqlite(&to, e))?;
        }
        let digest = digest_of(&partial)?;
        let holds = |n: &String| { let d = dir.join(n); std::fs::read_to_string(d.join("digest")).is_ok_and(|s| s == digest) && digest_of(&d).is_ok_and(|s| s == digest) };
        if let Some(newest) = newest.as_ref().filter(|n| holds(n)) {
            std::fs::remove_dir_all(&partial).map_err(|e| io(&partial, e))?;
            // A crash between that copy's rename and its folder's fsync: finish them now.
            sync(&dir)?;
            sync(dir.parent().unwrap_or(Path::new(".")))?;
            return Ok(Backup::Unchanged(dir.join(newest)));
        }
        let digest_file = partial.join("digest");
        std::fs::write(&digest_file, &digest).map_err(|e| io(&digest_file, e))?;
        for p in names.iter().map(|n| partial.join(n)).chain([digest_file, partial.clone()]) { sync(&p)?; }
        #[cfg(debug_assertions)]
        abort_point("mid-backup");
        let done = dir.join(&name);
        std::fs::rename(&partial, &done).map_err(|e| io(&done, e))?;
        mark_changed();
        sync(&dir)?;
        sync(dir.parent().unwrap_or(Path::new(".")))?;
        Ok(Backup::Made(done))
    })();
    if made.is_err() { let _ = std::fs::remove_dir_all(&partial); }
    made
}

/// This build's pending Rust migrations applied to `copy_in_memory`'s primary, by the code `migrate` runs, so `check`
/// assesses the state `run` and `serve` will start from (PLAN-B2 r2.2).
pub fn migrate_copy(copy: &Opened) -> Result<Vec<String>, StoreError> {
    apply(&copy.primary, &REGISTRY)
}

/// Every pending migration of this build applied to `c`, as `migrate` applies them (`deltabadger export`'s copy and its
/// canonical database, PLAN-B4b §2/§3). The caller holds the copy; nothing else is opened.
pub fn apply_pending(c: &Connection) -> Result<Vec<String>, StoreError> {
    apply(c, &REGISTRY)
}

/// Sets the connection timeout and foreign keys; 2.x owns the journal mode.
/// An install a migration has not given the balance stores reads 2.x's tables through views (`balance_store::fallback`).
pub fn configure(c: &Connection) -> rusqlite::Result<()> {
    c.busy_timeout(std::time::Duration::from_millis(5_000))?;
    c.pragma_update(None, "foreign_keys", "ON")?;
    crate::sync::balance_store::fallback(c)
}

#[cfg(test)]
mod backup_error_tests {
    use super::BackupError;
    use std::path::Path;

    /// A full disk can't be made in a test; the sorting of the errors that report one can.
    #[test]
    fn errors_are_sorted_by_what_the_user_can_do() {
        use std::io::{Error, ErrorKind};
        let p = Path::new("/x");
        assert_eq!(BackupError::io(p, Error::from(ErrorKind::StorageFull)), BackupError::DiskFull);
        assert_eq!(BackupError::io(p, Error::from(ErrorKind::QuotaExceeded)), BackupError::DiskFull);
        assert_eq!(BackupError::io(p, Error::from(ErrorKind::PermissionDenied)), BackupError::NotWritable);
        assert_eq!(BackupError::io(p, Error::from(ErrorKind::ReadOnlyFilesystem)), BackupError::NotWritable);
        assert!(matches!(BackupError::io(p, Error::from(ErrorKind::NotFound)), BackupError::Other(w) if w.starts_with("/x: ")));
        let sqlite = |code: i32| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        assert_eq!(BackupError::sqlite(p, sqlite(rusqlite::ffi::SQLITE_FULL)), BackupError::DiskFull);
        assert_eq!(BackupError::sqlite(p, sqlite(rusqlite::ffi::SQLITE_READONLY)), BackupError::NotWritable);
        assert_eq!(BackupError::sqlite(p, sqlite(rusqlite::ffi::SQLITE_CANTOPEN)), BackupError::NotWritable);
        assert!(matches!(BackupError::sqlite(p, sqlite(rusqlite::ffi::SQLITE_CORRUPT)), BackupError::Other(_)));
    }
}
