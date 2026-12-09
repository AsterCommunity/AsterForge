//! The decision without a database: names, the plan and the refusal's report.

use aster_forge_db::{DbError, DriverError, DriverStage};
use aster_forge_validation::ValidationErrorKind;
use aster_forge_validation::username::UsernamePolicy;
use sea_orm_migration::prelude::DbErr;

use super::{
    CanonicalColumns, CanonicalColumnsError, CanonicalForm, CanonicalTable, Rewrite, StoredRow,
    TableShape, is_plain_identifier,
};

const USERNAME: CanonicalForm = CanonicalForm::Username(UsernamePolicy::ASCII_4_TO_16);

/// Drive's tables: the users and the address claims.
fn drive() -> CanonicalColumns {
    CanonicalColumns::new()
        .table(
            CanonicalTable::new("users", "id")
                .unique("username", USERNAME)
                .unique("email", CanonicalForm::Email)
                .unique("pending_email", CanonicalForm::Email),
        )
        .table(CanonicalTable::new("user_email_claims", "id").unique("email", CanonicalForm::Email))
}

fn unbounded(columns: usize) -> TableShape {
    TableShape {
        capacities: vec![None; columns],
    }
}

fn user(key: i64, username: &str, email: &str, pending: Option<&str>) -> StoredRow {
    StoredRow {
        key,
        values: vec![
            Some(username.to_owned()),
            Some(email.to_owned()),
            pending.map(str::to_owned),
        ],
    }
}

fn claim(key: i64, email: &str) -> StoredRow {
    StoredRow {
        key,
        values: vec![Some(email.to_owned())],
    }
}

fn plan_drive(
    users: Vec<StoredRow>,
    claims: Vec<StoredRow>,
) -> Result<Vec<Vec<Rewrite>>, CanonicalColumnsError> {
    drive().plan(&[unbounded(3), unbounded(1)], &[users, claims])
}

#[test]
fn plain_identifiers() {
    for name in ["users", "u", "_x", "user_accounts_2", &"a".repeat(63)] {
        assert!(is_plain_identifier(name), "{name}");
    }
    for name in [
        "",
        "2users",
        "users;",
        "users\"",
        "us ers",
        "users`",
        "user-name",
        "usérs",
        &"a".repeat(64),
    ] {
        assert!(!is_plain_identifier(name), "{name}");
    }
}

#[test]
fn names_are_checked_before_anything_else() {
    let check = |columns: CanonicalColumns| columns.check_names();
    let invalid = check(CanonicalColumns::new().table(
        CanonicalTable::new("users\"; DROP TABLE users; --", "id").unique("username", USERNAME),
    ));
    assert!(matches!(
        invalid,
        Err(CanonicalColumnsError::InvalidName { name }) if name.starts_with("users\"")
    ));
    assert!(matches!(
        check(
            CanonicalColumns::new()
                .table(CanonicalTable::new("users", "id").unique("user name", USERNAME))
        ),
        Err(CanonicalColumnsError::InvalidName { name: "user name" })
    ));
    assert!(matches!(
        check(CanonicalColumns::new()),
        Err(CanonicalColumnsError::NoColumns)
    ));
    assert!(matches!(
        check(CanonicalColumns::new().table(CanonicalTable::new("users", "id"))),
        Err(CanonicalColumnsError::NoColumns)
    ));
    assert!(matches!(
        check(
            CanonicalColumns::new().table(
                CanonicalTable::new("users", "id")
                    .unique("username", USERNAME)
                    .column("UserName", CanonicalForm::Email)
            )
        ),
        Err(CanonicalColumnsError::DuplicateColumn {
            table: "users",
            column: "UserName"
        })
    ));
    assert!(matches!(
        check(
            CanonicalColumns::new()
                .table(CanonicalTable::new("users", "id").unique("ID", USERNAME))
        ),
        Err(CanonicalColumnsError::DuplicateColumn {
            table: "users",
            column: "ID"
        })
    ));
    assert!(matches!(
        check(
            drive().table(CanonicalTable::new("Users", "id").unique("email", CanonicalForm::Email))
        ),
        Err(CanonicalColumnsError::DuplicateTable { table: "Users" })
    ));
    check(drive()).expect("valid names");
}

#[test]
fn only_values_that_differ_are_rewritten() {
    let rewrites = plan_drive(
        vec![
            user(1, "alice", "alice@example.com", None),
            user(2, "Bob-1", "bob@example.com", Some("Bob@New.Example")),
            user(3, " carol ", "CAROL@example.com", None),
        ],
        vec![
            claim(1, "alice@example.com"),
            claim(2, "bob@example.com"),
            claim(3, "Bob@New.Example"),
            claim(4, "CAROL@example.com"),
        ],
    )
    .expect("nothing to refuse");
    assert_eq!(
        rewrites,
        vec![
            vec![
                Rewrite {
                    key: 2,
                    values: vec![
                        ("username", "bob-1".to_owned()),
                        ("pending_email", "bob@new.example".to_owned()),
                    ],
                },
                Rewrite {
                    key: 3,
                    values: vec![
                        ("username", "carol".to_owned()),
                        ("email", "carol@example.com".to_owned()),
                    ],
                },
            ],
            vec![
                Rewrite {
                    key: 3,
                    values: vec![("email", "bob@new.example".to_owned())],
                },
                Rewrite {
                    key: 4,
                    values: vec![("email", "carol@example.com".to_owned())],
                },
            ],
        ]
    );
    assert_eq!(
        plan_drive(
            vec![user(1, "alice", "alice@example.com", None)],
            vec![claim(1, "alice@example.com")]
        )
        .expect("canonical"),
        vec![Vec::new(), Vec::new()]
    );
}

#[test]
fn every_offender_of_every_table_is_listed() {
    let error = plan_drive(
        vec![
            user(1, "Alice", "alice@example.com", None),
            user(2, "alice", "a@example.com", Some("P@Example.com")),
            user(3, "Alice Smith", "smith@example.com", Some("p@example.com")),
            user(4, "abc", "abc@example.com", Some("not an address")),
            user(5, "ALICE ", "x@example.com", None),
            user(6, "dave", "A@Example.com", None),
        ],
        vec![
            claim(1, "a@example.com"),
            claim(2, "A@EXAMPLE.com"),
            claim(3, "good@example.com"),
        ],
    )
    .expect_err("refused");
    let CanonicalColumnsError::Refused {
        unparsable,
        collisions,
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!(
        unparsable
            .iter()
            .map(|value| (
                value.table,
                value.column,
                value.key,
                value.stored.as_str(),
                value.problem.kind()
            ))
            .collect::<Vec<_>>(),
        [
            (
                "users",
                "username",
                3,
                "Alice Smith",
                ValidationErrorKind::ForbiddenChar
            ),
            ("users", "username", 4, "abc", ValidationErrorKind::TooShort),
            (
                "users",
                "pending_email",
                4,
                "not an address",
                ValidationErrorKind::Malformed
            ),
        ]
    );
    assert_eq!(
        collisions
            .iter()
            .map(|collision| (
                collision.table,
                collision.column,
                collision.canonical.as_str(),
                collision
                    .rows
                    .iter()
                    .map(|row| (row.key, row.stored.as_str()))
                    .collect::<Vec<_>>(),
            ))
            .collect::<Vec<_>>(),
        [
            (
                "users",
                "username",
                "alice",
                vec![(1, "Alice"), (2, "alice"), (5, "ALICE ")]
            ),
            (
                "users",
                "email",
                "a@example.com",
                vec![(2, "a@example.com"), (6, "A@Example.com")]
            ),
            (
                "users",
                "pending_email",
                "p@example.com",
                vec![(2, "P@Example.com"), (3, "p@example.com")]
            ),
            (
                "user_email_claims",
                "email",
                "a@example.com",
                vec![(1, "a@example.com"), (2, "A@EXAMPLE.com")]
            ),
        ]
    );
}

#[test]
fn values_may_repeat_in_a_plain_column_and_null_stays() {
    let columns = CanonicalColumns::new()
        .table(CanonicalTable::new("users", "id").column("pending_email", CanonicalForm::Email));
    let rows = vec![
        StoredRow {
            key: 1,
            values: vec![None],
        },
        StoredRow {
            key: 2,
            values: vec![Some("B@x.example".to_owned())],
        },
        StoredRow {
            key: 3,
            values: vec![Some("b@x.example".to_owned())],
        },
    ];
    assert_eq!(
        columns.plan(&[unbounded(1)], &[rows]).expect("plan"),
        vec![vec![Rewrite {
            key: 2,
            values: vec![("pending_email", "b@x.example".to_owned())],
        }]]
    );
}

/// NFC can lengthen an address (U+0958 decomposes into two characters): a canonical value longer
/// than the column is refused as `TooLong`, exactly at the boundary.
#[test]
fn a_canonical_value_must_fit_its_column() {
    let columns = CanonicalColumns::new()
        .table(CanonicalTable::new("users", "id").unique("email", CanonicalForm::Email));
    let stored = "\u{0958}@x.co"; // 6 characters, 7 once canonical
    let rows = || {
        vec![vec![StoredRow {
            key: 1,
            values: vec![Some(stored.to_owned())],
        }]]
    };
    let shape = |capacity| TableShape {
        capacities: vec![Some(capacity)],
    };
    assert_eq!(
        columns.plan(&[shape(7)], &rows()).expect("fits at 7")[0][0].values[0]
            .1
            .chars()
            .count(),
        7
    );
    let error = columns.plan(&[shape(6)], &rows()).expect_err("7 > 6");
    let CanonicalColumnsError::Refused { unparsable, .. } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(unparsable.len(), 1);
    assert_eq!(unparsable[0].problem.kind(), ValidationErrorKind::TooLong);
    assert_eq!(unparsable[0].problem.field(), "email");
}

#[test]
fn display_and_debug_hold_no_value_and_the_report_lists_every_row() {
    let error = plan_drive(
        vec![
            user(1, "Alice", "alice@example.com", None),
            user(2, "alice", "bob@example.com", None),
            user(3, "bad\nname", "carol@example.com", None),
        ],
        Vec::new(),
    )
    .expect_err("refused");
    let display = error.to_string();
    assert_eq!(
        display,
        "1 stored values do not parse or fit and 1 canonical values several rows share; \
         no row was rewritten"
    );
    let debug = format!("{error:?}");
    for value in ["Alice", "alice", "bad", "example.com"] {
        assert!(!debug.contains(value), "{value} in {debug}");
    }
    let DbErr::Migration(report) = DbErr::from(error) else {
        panic!("a refusal is a migration error");
    };
    assert_eq!(
        report,
        "1 stored values do not parse or fit and 1 canonical values several rows share; \
         no row was rewritten. Correct or rename the listed rows (canonical values are what \
         Forge's parsers produce), then start again\n\
         - users.username of key 3: \"bad\\nname\" does not parse or fit (control_char: username \
         must not contain control characters)\n\
         - users.username \"alice\" is the canonical value of key 1 (\"Alice\"), key 2 (\"alice\")"
    );
}

/// The report lists at most 100 rows and counts the rest; the error keeps them all.
#[test]
fn the_report_is_capped() {
    let rows: Vec<StoredRow> = (1..=130)
        .map(|key| user(key, "x", &format!("u{key}@example.com"), None))
        .collect();
    let error = plan_drive(rows, Vec::new()).expect_err("refused");
    let CanonicalColumnsError::Refused { unparsable, .. } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(unparsable.len(), 130);
    let DbErr::Migration(report) = DbErr::from(error) else {
        panic!("a refusal is a migration error");
    };
    assert_eq!(
        report
            .lines()
            .filter(|line| line.starts_with("- users."))
            .count(),
        100
    );
    assert!(report.ends_with("\n- and 30 more"), "{report}");
}

#[test]
fn a_failed_statement_passes_the_driver_error_through() {
    let error = CanonicalColumnsError::from(DbErr::Custom("driver text".to_owned()));
    assert_eq!(
        error.to_string(),
        "canonicalizing the stored values failed in the database"
    );
    assert!(matches!(DbErr::from(error), DbErr::Custom(text) if text == "driver text"));
    let unknown = CanonicalColumnsError::Database(DbError::CommitOutcomeUnknown(DriverError::new(
        DriverStage::Commit,
        DbErr::Custom("commit text".to_owned()),
    )));
    assert!(matches!(DbErr::from(unknown), DbErr::Custom(text) if text == "commit text"));
}

/// A failed statement of the byte-exact step (an `ALTER TABLE` that timed out) reaches the
/// migration as the driver's own error, not as a refusal.
#[test]
fn a_failed_byte_exact_statement_passes_the_driver_error_through() {
    let error = CanonicalColumnsError::from(aster_forge_db_migration::ByteExactColumnsError::from(
        DbErr::Custom("alter text".to_owned()),
    ));
    assert!(matches!(DbErr::from(error), DbErr::Custom(text) if text == "alter text"));
}
