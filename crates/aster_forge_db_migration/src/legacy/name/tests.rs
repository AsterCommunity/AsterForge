use std::collections::{BTreeSet, HashSet};
use std::hash::{BuildHasher, RandomState};

use sea_orm_migration::sea_orm::DatabaseBackend;

use super::{ColumnName, TableName};

const CASE_INSENSITIVE: [DatabaseBackend; 2] = [DatabaseBackend::Sqlite, DatabaseBackend::MySql];

/// Every name pair `Eq` calls equal hashes equally, and `Ord` agrees with `Eq`.
fn assert_consistent(names: &[ColumnName<'_>]) {
    let hasher = RandomState::new();
    for left in names {
        for right in names {
            assert_eq!(
                left == right,
                left.cmp(right).is_eq(),
                "Eq and Ord disagree on {left:?} and {right:?}"
            );
            if left == right {
                assert_eq!(
                    hasher.hash_one(left),
                    hasher.hash_one(right),
                    "{left:?} and {right:?} are equal but hash differently"
                );
            }
        }
    }
}

const SPELLINGS: [&str; 7] = ["action", "ACTION", "Action", "actions", "act", "", "äction"];

#[test]
fn case_insensitive_backends_ignore_ascii_case_only() {
    for backend in CASE_INSENSITIVE {
        let name = |raw| ColumnName::compared(backend, raw);
        assert_eq!(name("action"), name("ACTION"), "{backend:?}");
        assert_eq!(name("user_id"), name("User_ID"), "{backend:?}");
        assert_ne!(name("action"), name("actions"), "{backend:?}");
        // Only ASCII letters fold.
        assert_ne!(name("äction"), name("Äction"), "{backend:?}");
        assert_consistent(&SPELLINGS.map(name));
    }
}

#[test]
fn postgres_compares_exactly() {
    let name = |raw| ColumnName::compared(DatabaseBackend::Postgres, raw);
    assert_ne!(name("action"), name("ACTION"));
    assert_ne!(name("action"), name("Action"));
    assert_eq!(name("ACTION"), name("ACTION"));
    assert_consistent(&SPELLINGS.map(name));
}

#[test]
fn sets_follow_the_backend_rule() {
    for backend in CASE_INSENSITIVE {
        let names = ["ACTION", "action", "Note"].map(|raw| ColumnName::compared(backend, raw));
        let hashed: HashSet<_> = names.iter().copied().collect();
        let ordered: BTreeSet<_> = names.iter().copied().collect();
        assert_eq!(hashed.len(), 2, "{backend:?}");
        assert_eq!(ordered.len(), 2, "{backend:?}");
        for raw in ["Action", "NOTE"] {
            let name = ColumnName::compared(backend, raw);
            assert!(hashed.contains(&name), "{backend:?}: {raw}");
            assert!(ordered.contains(&name), "{backend:?}: {raw}");
        }
    }
    let names = ["ACTION", "action", "Note"]
        .map(|raw| ColumnName::compared(DatabaseBackend::Postgres, raw));
    let hashed: HashSet<_> = names.iter().copied().collect();
    let ordered: BTreeSet<_> = names.iter().copied().collect();
    assert_eq!(hashed.len(), 3);
    assert_eq!(
        ordered.iter().map(ColumnName::as_str).collect::<Vec<_>>(),
        ["ACTION", "Note", "action"]
    );
    assert!(!hashed.contains(&ColumnName::compared(DatabaseBackend::Postgres, "NOTE")));
}

#[test]
fn names_built_for_different_rules_are_never_equal() {
    let exact = ColumnName::compared(DatabaseBackend::Postgres, "action");
    for backend in CASE_INSENSITIVE {
        let folded = ColumnName::compared(backend, "action");
        assert_ne!(exact, folded, "{backend:?}");
        assert!(!exact.cmp(&folded).is_eq(), "{backend:?}");
        let set: HashSet<_> = [exact, folded].into_iter().collect();
        assert_eq!(set.len(), 2, "{backend:?}");
    }
    // SQLite and MySQL share the rule.
    assert_eq!(
        ColumnName::compared(DatabaseBackend::Sqlite, "Action"),
        ColumnName::compared(DatabaseBackend::MySql, "action")
    );
}

#[test]
fn table_names_follow_the_same_rules() {
    for backend in CASE_INSENSITIVE {
        assert_eq!(
            TableName::compared(backend, "ASTER_FORGE_AUDIT_LOGS"),
            TableName::compared(backend, "aster_forge_audit_logs"),
            "{backend:?}"
        );
    }
    assert_ne!(
        TableName::compared(DatabaseBackend::Postgres, "ASTER_FORGE_AUDIT_LOGS"),
        TableName::compared(DatabaseBackend::Postgres, "aster_forge_audit_logs")
    );
    assert_eq!(
        TableName::compared(DatabaseBackend::Postgres, "Audit").as_str(),
        "Audit"
    );
}
