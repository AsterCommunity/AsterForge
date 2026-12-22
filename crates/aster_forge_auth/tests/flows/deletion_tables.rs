//! Every Forge table, from every crate's schema snapshots, classified by what an account's
//! deletion does with it (47, 2026-12-10). A new table fails here until it is classified; a
//! classified column that is renamed or dropped fails too.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// What a deletion does with a table.
#[derive(Clone, Copy, Debug)]
pub(super) enum Class {
    /// It holds the account's rows, keyed by these columns: what the deletion does with them.
    AccountOwned(&'static [&'static str], Fate),
    /// It names an account as who acted (or what was acted on), in these columns: kept, for the
    /// reason given.
    ReferencesAccountAsActor(&'static [&'static str], &'static str),
    /// It holds no account's data: why.
    NoAccountData(&'static str),
}

/// What step 1 of a deletion does with an account-owned table's rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fate {
    /// Forge deletes them, in the deletion's transaction (checked by the deletion test).
    DeletedByForge,
    /// Forge deletes them in the same step with an optional feature, through this call (checked
    /// by that feature's test).
    DeletedByForgeWithFeature(&'static str),
    /// The row stays, for the reason given.
    Kept(&'static str),
}

/// Every table of every crate.
pub(super) const TABLES: [(&str, Class); 22] = [
    (
        "aster_forge_audit_logs",
        Class::ReferencesAccountAsActor(
            &["user_id", "entity_id"],
            "history: the id names one account forever (the row is never reused)",
        ),
    ),
    (
        "aster_forge_auth_accounts",
        Class::AccountOwned(
            &["id"],
            Fate::Kept("marked deleted, for the keys that point at it"),
        ),
    ),
    (
        "aster_forge_auth_first_account",
        Class::NoAccountData("one row saying an account existed here once"),
    ),
    (
        "aster_forge_auth_invitations",
        Class::ReferencesAccountAsActor(
            &["issued_by", "accepted_account_id"],
            "who invited and which account an acceptance created: history (an accepted \
             invitation keeps no address, the account has it)",
        ),
    ),
    (
        "aster_forge_auth_pending_sign_ins",
        Class::AccountOwned(&["account_id"], Fate::DeletedByForge),
    ),
    (
        "aster_forge_auth_recovery_codes",
        Class::AccountOwned(&["account_id"], Fate::DeletedByForge),
    ),
    (
        "aster_forge_auth_sessions",
        Class::AccountOwned(&["account_id"], Fate::DeletedByForge),
    ),
    (
        "aster_forge_auth_totp_factors",
        Class::AccountOwned(&["account_id"], Fate::DeletedByForge),
    ),
    (
        "aster_forge_auth_username_holds",
        Class::NoAccountData("names held for registrations, keyed by name"),
    ),
    (
        "aster_forge_auth_verification_cooldowns",
        // The account's slots go; an address's slots belong to the address.
        Class::AccountOwned(&["subject_digest"], Fate::DeletedByForge),
    ),
    (
        "aster_forge_auth_verification_tokens",
        Class::AccountOwned(&["subject"], Fate::DeletedByForge),
    ),
    (
        "aster_forge_system_config",
        Class::ReferencesAccountAsActor(&["updated_by"], "who changed a setting: history"),
    ),
    (
        "aster_forge_system_config_lock",
        Class::NoAccountData("one row whose lock serializes dependency-validated config writes"),
    ),
    (
        "aster_forge_external_auth_identities",
        Class::AccountOwned(
            &["account_id"],
            Fate::DeletedByForgeWithFeature(
                "external::store::delete_account_identities_in, feature `external`: \
                 external::sign_in::tests::deletion",
            ),
        ),
    ),
    (
        "aster_forge_external_auth_login_flows",
        Class::NoAccountData("a sign-in before any account is known"),
    ),
    (
        "aster_forge_external_auth_pending_flows",
        Class::NoAccountData(
            "a sign-in's claims before its identity is linked: no account key (expires within \
             an hour)",
        ),
    ),
    (
        "aster_forge_mail_outbox",
        Class::AccountOwned(
            &["to_address"],
            Fate::Kept(
                "a delivery record by address, no account key; the links in it are dead with \
                 the account's tokens",
            ),
        ),
    ),
    (
        "aster_forge_runtime_leases",
        Class::NoAccountData("owner_id is a runtime instance"),
    ),
    (
        "aster_forge_scheduled_tasks",
        Class::NoAccountData("task schedules"),
    ),
    (
        "aster_forge_scheduled_task_events",
        Class::NoAccountData("a scheduled task's run history (#771)"),
    ),
    (
        "aster_forge_tasks",
        Class::NoAccountData(
            "queued work: claimed_by is a runtime instance; target, dedupe key and subject are \
             the product's opaque keys",
        ),
    ),
    (
        "aster_forge_task_lanes",
        Class::NoAccountData("per-lane claim quotas"),
    ),
];

/// Columns named like an account key that are not one: a runtime instance, a task's or a mail's
/// claimer, a task's product scope key, a provider's subject.
const NOT_ACCOUNTS: [(&str, &str); 7] = [
    ("aster_forge_runtime_leases", "owner_id"),
    ("aster_forge_scheduled_tasks", "claim_owner_id"),
    ("aster_forge_tasks", "claimed_by"),
    ("aster_forge_tasks", "subject"),
    ("aster_forge_mail_outbox", "claimed_by"),
    ("aster_forge_external_auth_identities", "subject"),
    ("aster_forge_external_auth_pending_flows", "subject"),
];

/// Whether `column` is named like a key of an account.
fn looks_like_an_account(column: &str) -> bool {
    column == "account_id"
        || column.ends_with("_account_id")
        || column == "user_id"
        || column.ends_with("_by")
        || column.ends_with("owner_id")
        || column.starts_with("subject")
        || column == "entity_id"
}

/// Every table in every crate's `SQLite` schema snapshot, with its columns.
fn snapshot_tables() -> BTreeMap<String, BTreeSet<String>> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut tables = BTreeMap::new();
    for krate in std::fs::read_dir(&crates).expect("crates") {
        let schema = krate.expect("crate").path().join("schema/sqlite");
        let Ok(files) = std::fs::read_dir(&schema) else {
            continue;
        };
        for file in files {
            let path = file.expect("file").path();
            let table = path
                .file_stem()
                .expect("stem")
                .to_string_lossy()
                .into_owned();
            let text = std::fs::read_to_string(&path).expect("snapshot");
            let columns = text
                .lines()
                .filter_map(|line| line.strip_prefix("table def \""))
                .filter_map(|def| def.split('"').next())
                .map(str::to_owned)
                .collect();
            tables.insert(table, columns);
        }
    }
    tables
}

/// Every snapshot table is classified, no classified table is missing, and every classified
/// column exists; the scan read columns (a snapshot format change would read none).
#[test]
fn every_table_is_classified() {
    let tables = snapshot_tables();
    assert!(
        tables.values().all(|columns| !columns.is_empty()),
        "every snapshot has columns: the scan reads the snapshot format"
    );
    let classified: BTreeSet<&str> = TABLES.iter().map(|(table, _)| *table).collect();
    let scanned: BTreeSet<&str> = tables.keys().map(String::as_str).collect();
    assert_eq!(
        scanned, classified,
        "every table classified for an account's deletion"
    );
    for (table, class) in TABLES {
        // Every classification says why.
        let (columns, why) = match class {
            Class::AccountOwned(columns, Fate::DeletedByForge) => (columns, "Forge deletes them"),
            Class::AccountOwned(
                columns,
                Fate::DeletedByForgeWithFeature(call) | Fate::Kept(call),
            )
            | Class::ReferencesAccountAsActor(columns, call) => (columns, call),
            Class::NoAccountData(why) => (&[][..], why),
        };
        assert!(!why.is_empty(), "{table}: a reason");
        for column in columns {
            assert!(
                tables[table].contains(*column),
                "{table}.{column} is still there"
            );
        }
    }
}

/// A column named like an account key in a classified table is one of its classified columns, or
/// known not to be an account's: a new account column of an existing table fails here.
#[test]
fn every_account_like_column_is_classified() {
    let tables = snapshot_tables();
    let classified: BTreeMap<&str, &[&str]> = TABLES
        .iter()
        .map(|(table, class)| {
            let columns = match class {
                Class::AccountOwned(columns, _) | Class::ReferencesAccountAsActor(columns, _) => {
                    *columns
                }
                Class::NoAccountData(_) => &[][..],
            };
            (*table, columns)
        })
        .collect();
    let mut found = 0;
    for (table, columns) in &tables {
        for column in columns
            .iter()
            .filter(|column| looks_like_an_account(column))
        {
            found += 1;
            let listed = classified
                .get(table.as_str())
                .is_some_and(|listed| listed.contains(&column.as_str()))
                || NOT_ACCOUNTS.contains(&(table.as_str(), column.as_str()));
            assert!(
                listed,
                "{table}.{column} looks like an account's: classify it"
            );
        }
    }
    assert!(
        found >= 10,
        "the scan finds the known account-like columns ({found})"
    );
}
