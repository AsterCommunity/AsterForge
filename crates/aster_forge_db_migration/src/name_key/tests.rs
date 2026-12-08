//! The pure parts of [`NameKeyColumns`]: the configuration checks, the plan and the report.

use aster_forge_validation::name_key::FoldedName;
use sea_orm_migration::prelude::{Alias, DbErr, Expr};

use super::*;

fn files() -> NameKeyTable {
    NameKeyTable::new("files", "id", "name", "name_key")
        .scope(Expr::col(Alias::new("folder_id")))
        .scope(Expr::col(Alias::new("live")))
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

#[test]
fn rows_sharing_a_key_within_a_scope_collide() {
    let rows = [
        row(1, Some("Report.pdf"), &[Some(7), Some(1)]),
        row(2, Some("report.PDF"), &[Some(7), Some(1)]),
        row(3, Some("REPORT.pdf"), &[Some(7), Some(1)]),
        // Another folder.
        row(4, Some("report.pdf"), &[Some(8), Some(1)]),
        // Deleted: a NULL scope value conflicts with nothing, not even another deleted row of the
        // same name and folder.
        row(5, Some("report.pdf"), &[Some(7), None]),
        row(13, Some("Report.PDF"), &[Some(7), None]),
        // Another name.
        row(6, Some("report.pdf.bak"), &[Some(7), Some(1)]),
        // No name: conflicts with nothing.
        row(7, None, &[Some(7), Some(1)]),
        row(8, None, &[Some(7), Some(1)]),
        // NFC against NFD, and ß against ss, in folder 9.
        row(9, Some("caf\u{e9}"), &[Some(9), Some(1)]),
        row(10, Some("cafe\u{301}"), &[Some(9), Some(1)]),
        row(11, Some("stra\u{df}e"), &[Some(9), Some(1)]),
        row(12, Some("STRASSE"), &[Some(9), Some(1)]),
    ];
    let mut collisions = Vec::new();
    let writes = files()
        .plan(&rows, false, &mut collisions)
        .expect("ids are unique");
    assert!(writes.is_empty(), "a check plans no writes");
    let groups: Vec<(Vec<i64>, Vec<i64>)> = collisions
        .iter()
        .map(|collision| {
            assert_eq!(collision.table, "files");
            (
                collision.scope.clone(),
                collision.rows.iter().map(|row| row.id).collect(),
            )
        })
        .collect();
    assert_eq!(
        groups,
        [
            (vec![7, 1], vec![1, 2, 3]),
            (vec![9, 1], vec![9, 10]),
            (vec![9, 1], vec![11, 12]),
        ]
    );
    assert_eq!(collisions[0].rows[1].name, "report.PDF");
}

#[test]
fn without_scope_the_whole_table_is_one_scope() {
    let profiles = NameKeyTable::new("profiles", "id", "name", "name_key");
    let rows = [
        row(1, Some("Notch"), &[]),
        row(2, Some("notch"), &[]),
        row(3, Some("jeb_"), &[]),
    ];
    let mut collisions = Vec::new();
    profiles
        .plan(&rows, false, &mut collisions)
        .expect("ids are unique");
    assert_eq!(collisions.len(), 1);
    assert_eq!(collisions[0].scope, Vec::<i64>::new());
    assert_eq!(
        collisions[0]
            .rows
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        [1, 2]
    );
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
    let rows = [
        current,
        missing,
        wrong,
        stale_without_name,
        empty_without_name,
    ];
    let mut collisions = Vec::new();
    let writes = files()
        .plan(&rows, true, &mut collisions)
        .expect("ids are unique");
    assert_eq!(collisions, Vec::new());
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
        ]
    );
}

#[test]
fn an_id_that_repeats_is_refused() {
    let rows = [
        row(1, Some("a"), &[Some(1), Some(1)]),
        row(1, Some("b"), &[Some(1), Some(1)]),
    ];
    let error = files()
        .plan(&rows, true, &mut Vec::new())
        .expect_err("the id repeats");
    assert!(matches!(
        error,
        NameKeyColumnsError::IdNotUnique {
            table: "files",
            id: 1
        }
    ));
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
    let error = NameKeyColumnsError::Refused {
        collisions: vec![collision(1)],
    };
    assert!(!error.to_string().contains("forged"));
    assert!(!format!("{error:?}").contains("forged"));
    let DbErr::Migration(report) = DbErr::from(error) else {
        panic!("a refusal becomes DbErr::Migration");
    };
    assert_eq!(report.lines().count(), 2, "{report}");
    assert!(
        report.ends_with("- files scope [0, 1]: id 1 (\"a\\nforged line\"), id 2 (\"A\")"),
        "{report}"
    );

    let many = NameKeyColumnsError::Refused {
        collisions: (0..102).map(collision).collect(),
    };
    let DbErr::Migration(report) = DbErr::from(many) else {
        panic!("a refusal becomes DbErr::Migration");
    };
    assert_eq!(report.lines().count(), 1 + super::error::REPORT_LINES + 1);
    assert!(report.ends_with("- and 2 more"), "{report}");
}
