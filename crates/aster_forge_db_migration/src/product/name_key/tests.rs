//! The pure parts of [`NameKeyColumns`]: the configuration checks, the plan and the report.
//! The id check, the pages and the lock are tested on every backend in
//! `tests/name_key_columns.rs`.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_validation::name_key::FoldedName;
use sea_orm_migration::prelude::DbErr;

use super::plan::{Group, KeyWrite, StoredKeys, StoredRow, TablePlan};
use super::*;

fn files() -> NameKeyTable {
    NameKeyTable::new("files", "id", "name", "name_key")
}

fn row(id: i64, name: Option<&str>, scope: &[Option<i64>]) -> StoredRow {
    StoredRow {
        id,
        name: name.map(str::to_owned),
        scope: scope.to_vec(),
        key: None,
    }
}

fn key_of(name: &str) -> Vec<u8> {
    FoldedName::new(name).key().as_bytes().to_vec()
}

/// The groups and writes of `rows`, added in the given order (pages arrive by id, but the plan
/// must not depend on it).
fn plan(
    scope_len: usize,
    stored_keys: StoredKeys,
    rows: &[StoredRow],
) -> (Vec<Group>, Vec<KeyWrite>) {
    let mut plan = TablePlan::new(scope_len, stored_keys);
    for row in rows {
        plan.add(row);
    }
    plan.finish()
}

fn groups(groups: &[Group]) -> Vec<(Vec<i64>, Vec<i64>)> {
    groups
        .iter()
        .map(|group| (group.scope.clone(), group.ids.clone()))
        .collect()
}

#[test]
fn rows_sharing_a_key_within_a_scope_collide() {
    let rows = [
        row(12, Some("STRASSE"), &[Some(9), Some(1)]),
        row(1, Some("Report.pdf"), &[Some(7), Some(1)]),
        row(3, Some("REPORT.pdf"), &[Some(7), Some(1)]),
        row(2, Some("report.PDF"), &[Some(7), Some(1)]),
        // Another folder.
        row(4, Some("report.pdf"), &[Some(8), Some(1)]),
        // Deleted: a NULL scope value conflicts with nothing, not even another deleted row of the
        // same name and folder.
        row(5, Some("report.pdf"), &[Some(7), None]),
        row(13, Some("Report.PDF"), &[Some(7), None]),
        // The same values in another order are another scope.
        row(14, Some("report.pdf"), &[Some(1), Some(7)]),
        // Another name.
        row(6, Some("report.pdf.bak"), &[Some(7), Some(1)]),
        // No name: conflicts with nothing.
        row(7, None, &[Some(7), Some(1)]),
        row(8, None, &[Some(7), Some(1)]),
        // NFC against NFD, and ß against ss, in folder 9.
        row(9, Some("caf\u{e9}"), &[Some(9), Some(1)]),
        row(10, Some("cafe\u{301}"), &[Some(9), Some(1)]),
        row(11, Some("stra\u{df}e"), &[Some(9), Some(1)]),
    ];
    let (found, writes) = plan(2, StoredKeys::Skipped, &rows);
    assert_eq!(writes, Vec::new(), "a check plans no writes");
    assert_eq!(
        groups(&found),
        [
            (vec![7, 1], vec![1, 2, 3]),
            (vec![9, 1], vec![9, 10]),
            (vec![9, 1], vec![11, 12]),
        ]
    );
}

#[test]
fn without_scope_the_whole_table_is_one_scope() {
    let rows = [
        row(1, Some("Notch"), &[]),
        row(2, Some("notch"), &[]),
        row(3, Some("jeb_"), &[]),
        row(4, Some("NOTCH"), &[]),
    ];
    let (found, _) = plan(0, StoredKeys::Skipped, &rows);
    assert_eq!(groups(&found), [(Vec::new(), vec![1, 2, 4])]);
}

#[test]
fn no_rows_no_groups() {
    let (found, writes) = plan(2, StoredKeys::Read, &[]);
    assert_eq!((found, writes), (Vec::new(), Vec::new()));
}

#[test]
fn a_fill_writes_only_keys_that_differ() {
    let mut current = row(1, Some("a.txt"), &[Some(1), Some(1)]);
    current.key = Some(key_of("A.TXT"));
    let missing = row(2, Some("b.txt"), &[Some(1), Some(1)]);
    let mut wrong = row(3, Some("c.txt"), &[Some(1), Some(1)]);
    wrong.key = Some(vec![0; 16]);
    let mut stale_without_name = row(4, None, &[Some(1), Some(1)]);
    stale_without_name.key = Some(key_of("d.txt"));
    let empty_without_name = row(5, None, &[Some(1), Some(1)]);
    let mut deleted = row(6, Some("e.txt"), &[Some(1), None]);
    deleted.key = Some(key_of("other.txt"));
    let rows = [
        current,
        missing,
        wrong,
        stale_without_name,
        empty_without_name,
        deleted,
    ];
    let (found, writes) = plan(2, StoredKeys::Read, &rows);
    assert_eq!(found, Vec::new());
    assert_eq!(
        writes,
        [
            KeyWrite {
                id: 2,
                key: Some(FoldedName::new("b.txt").key()),
            },
            KeyWrite {
                id: 3,
                key: Some(FoldedName::new("c.txt").key()),
            },
            KeyWrite { id: 4, key: None },
            // A row outside every scope still gets its key.
            KeyWrite {
                id: 6,
                key: Some(FoldedName::new("e.txt").key()),
            },
        ]
    );
}

#[test]
fn configuration_errors_come_before_any_database_access() {
    let cases = [
        (NameKeyColumns::new(), "NoTables"),
        (
            NameKeyColumns::new().table(NameKeyTable::new("files", "id", "na me", "name_key")),
            "InvalidName",
        ),
        (
            NameKeyColumns::new().table(NameKeyTable::new("1files", "id", "name", "name_key")),
            "InvalidName",
        ),
        (
            NameKeyColumns::new().table(NameKeyTable::new(
                "files",
                "id",
                "name",
                "kxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            )),
            "InvalidName",
        ),
        (
            NameKeyColumns::new()
                .table(files())
                .table(NameKeyTable::new("FILES", "id", "name", "name_key")),
            "DuplicateTable",
        ),
        (
            NameKeyColumns::new().table(NameKeyTable::new("files", "id", "ID", "name_key")),
            "DuplicateColumn",
        ),
        (
            NameKeyColumns::new().table(NameKeyTable::new("files", "id", "name", "Name")),
            "DuplicateColumn",
        ),
        (
            NameKeyColumns::new().table(NameKeyTable::new("files", "id", "name", "id")),
            "DuplicateColumn",
        ),
    ];
    for (columns, expected) in cases {
        let error = columns.check_names().expect_err(expected);
        let kind = match error {
            NameKeyColumnsError::NoTables => "NoTables",
            NameKeyColumnsError::InvalidName { .. } => "InvalidName",
            NameKeyColumnsError::DuplicateTable { .. } => "DuplicateTable",
            NameKeyColumnsError::DuplicateColumn { .. } => "DuplicateColumn",
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(kind, expected);
    }
    // 63 bytes is the limit; 64 is refused above.
    NameKeyColumns::new()
        .table(NameKeyTable::new(
            "files",
            "id",
            "name",
            "kxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        ))
        .check_names()
        .expect("63 bytes is allowed");
}

#[test]
fn the_report_lists_every_group_escaped_and_display_lists_none() {
    let collision = |id: i64| NameKeyCollision {
        table: "files",
        scope: vec![0, id],
        rows: vec![
            NamedRow {
                id,
                name: "a\nforged line".to_owned(),
            },
            NamedRow {
                id: id + 1,
                name: "A".to_owned(),
            },
        ],
    };
    let error = NameKeyColumnsError::Refused(NameKeyRefusal {
        collisions: vec![collision(1)],
    });
    assert!(!error.to_string().contains("forged"));
    assert!(!format!("{error:?}").contains("forged"));
    let DbErr::Migration(report) = DbErr::from(error) else {
        panic!("a refusal becomes DbErr::Migration");
    };
    assert_eq!(report.lines().count(), 2, "{report}");
    assert!(
        report.starts_with(
            "1 groups of rows share a name key within their scope; no key was written. Rename"
        ),
        "the fill's refusal says it wrote nothing: {report}"
    );
    assert!(
        report.ends_with("- files scope [0, 1]: id 1 (\"a\\nforged line\"), id 2 (\"A\")"),
        "{report}"
    );

    let many = NameKeyColumnsError::Refused(NameKeyRefusal {
        collisions: (0..102).map(collision).collect(),
    });
    let DbErr::Migration(report) = DbErr::from(many) else {
        panic!("a refusal becomes DbErr::Migration");
    };
    assert_eq!(report.lines().count(), 1 + crate::REFUSAL_REPORT_LINES + 1);
    assert!(report.ends_with("- and 2 more"), "{report}");

    // A group of many rows lists the first ones and how many more.
    let crowded = NameKeyColumnsError::Refused(NameKeyRefusal {
        collisions: vec![NameKeyCollision {
            table: "files",
            scope: vec![0],
            rows: (1..=25)
                .map(|id| NamedRow {
                    id,
                    name: "untitled".to_owned(),
                })
                .collect(),
        }],
    });
    let DbErr::Migration(report) = DbErr::from(crowded) else {
        panic!("a refusal becomes DbErr::Migration");
    };
    let line = report.lines().next_back().unwrap_or_default();
    assert_eq!(
        line.matches(" id ").count(),
        super::error::REPORT_ROWS,
        "{line}"
    );
    assert!(line.contains("id 20 ("), "{line}");
    assert!(!line.contains("id 21 ("), "{line}");
    assert!(line.ends_with(", and 5 more rows"), "{line}");
}
