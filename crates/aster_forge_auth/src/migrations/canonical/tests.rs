//! The decision without a database: names, the plan and the refusal's report.

use aster_forge_validation::ValidationErrorKind;
use aster_forge_validation::username::UsernamePolicy;
use sea_orm_migration::prelude::DbErr;

use super::{
    CanonicalColumns, CanonicalColumnsError, CanonicalForm, Rewrite, StoredRow, is_plain_identifier,
};

const USERNAME: CanonicalForm = CanonicalForm::Username(UsernamePolicy::ASCII_4_TO_16);

fn users() -> CanonicalColumns {
    CanonicalColumns::new("users", "id")
        .unique("username", USERNAME)
        .unique("email", CanonicalForm::Email)
        .column("pending_email", CanonicalForm::Email)
}

fn row(key: i64, username: &str, email: &str, pending: Option<&str>) -> StoredRow {
    StoredRow {
        key,
        values: vec![
            Some(username.to_owned()),
            Some(email.to_owned()),
            pending.map(str::to_owned),
        ],
    }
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
    let invalid = CanonicalColumns::new("users\"; DROP TABLE users; --", "id")
        .unique("username", USERNAME)
        .check_names();
    assert!(matches!(
        invalid,
        Err(CanonicalColumnsError::InvalidName { name }) if name.starts_with("users\"")
    ));
    let invalid_column = CanonicalColumns::new("users", "id")
        .unique("user name", USERNAME)
        .check_names();
    assert!(matches!(
        invalid_column,
        Err(CanonicalColumnsError::InvalidName { name: "user name" })
    ));
    assert!(matches!(
        CanonicalColumns::new("users", "id").check_names(),
        Err(CanonicalColumnsError::NoColumns)
    ));
    assert!(matches!(
        CanonicalColumns::new("users", "id")
            .unique("username", USERNAME)
            .column("UserName", CanonicalForm::Email)
            .check_names(),
        Err(CanonicalColumnsError::DuplicateColumn { column: "UserName" })
    ));
    assert!(matches!(
        CanonicalColumns::new("users", "id")
            .unique("ID", USERNAME)
            .check_names(),
        Err(CanonicalColumnsError::DuplicateColumn { column: "ID" })
    ));
    users().check_names().expect("valid names");
}

#[test]
fn only_values_that_differ_are_rewritten() {
    let rewrites = users()
        .plan(vec![
            row(1, "alice", "alice@example.com", None),
            row(2, "Bob-1", "bob@example.com", Some("Bob@Example.COM")),
            row(3, " carol ", "CAROL@example.com", None),
        ])
        .expect("nothing to refuse");
    assert_eq!(
        rewrites,
        vec![
            Rewrite {
                key: 2,
                values: vec![
                    ("username", "bob-1".to_owned()),
                    ("pending_email", "bob@example.com".to_owned()),
                ],
            },
            Rewrite {
                key: 3,
                values: vec![
                    ("username", "carol".to_owned()),
                    ("email", "carol@example.com".to_owned()),
                ],
            },
        ]
    );
    assert_eq!(
        users()
            .plan(vec![row(1, "alice", "alice@example.com", None)])
            .expect("canonical"),
        Vec::new()
    );
}

#[test]
fn every_offender_is_listed_and_nothing_is_planned() {
    let error = users()
        .plan(vec![
            row(1, "Alice", "alice@example.com", None),
            row(2, "alice", "a@example.com", None),
            row(3, "Alice Smith", "smith@example.com", None),
            row(4, "abc", "abc@example.com", Some("not an address")),
            row(5, "ALICE ", "x@example.com", None),
            row(6, "dave", "A@Example.com", None),
            row(7, "erin", "erin@example.com", Some("a@example.com")),
            row(8, "frank", "frank@example.com", Some("a@example.com")),
        ])
        .expect_err("refused");
    let CanonicalColumnsError::Refused {
        table,
        unparsable,
        collisions,
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!(table, "users");
    let unparsable: Vec<_> = unparsable
        .iter()
        .map(|value| {
            (
                value.column,
                value.key,
                value.stored.as_str(),
                value.problem.kind(),
            )
        })
        .collect();
    assert_eq!(
        unparsable,
        [
            (
                "username",
                3,
                "Alice Smith",
                ValidationErrorKind::ForbiddenChar
            ),
            ("username", 4, "abc", ValidationErrorKind::TooShort),
            (
                "pending_email",
                4,
                "not an address",
                ValidationErrorKind::Malformed
            ),
        ]
    );
    let collisions: Vec<_> = collisions
        .iter()
        .map(|collision| {
            (
                collision.column,
                collision.canonical.as_str(),
                collision
                    .rows
                    .iter()
                    .map(|row| (row.key, row.stored.as_str()))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    // Pending addresses may repeat: rows 7 and 8 are not a collision.
    assert_eq!(
        collisions,
        [
            (
                "username",
                "alice",
                vec![(1, "Alice"), (2, "alice"), (5, "ALICE ")]
            ),
            (
                "email",
                "a@example.com",
                vec![(2, "a@example.com"), (6, "A@Example.com")]
            ),
        ]
    );
}

#[test]
fn null_values_are_left_alone() {
    let columns =
        CanonicalColumns::new("users", "id").column("pending_email", CanonicalForm::Email);
    let rows = vec![
        StoredRow {
            key: 1,
            values: vec![None],
        },
        StoredRow {
            key: 2,
            values: vec![Some("B@x.example".to_owned())],
        },
    ];
    assert_eq!(
        columns.plan(rows).expect("plan"),
        vec![Rewrite {
            key: 2,
            values: vec![("pending_email", "b@x.example".to_owned())],
        }]
    );
}

#[test]
fn display_and_debug_hold_no_value_and_the_report_lists_every_row() {
    let error = users()
        .plan(vec![
            row(1, "Alice", "alice@example.com", None),
            row(2, "alice", "bob@example.com", None),
            row(3, "bad\nname", "carol@example.com", None),
        ])
        .expect_err("refused");
    let display = error.to_string();
    assert_eq!(
        display,
        "users holds 1 values that do not parse and 1 canonical values several rows share; \
         nothing changed"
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
        "users holds 1 values that do not parse and 1 canonical values several rows share; \
         nothing changed. Correct or rename the listed rows (canonical values are what Forge's \
         parsers produce), then start again\n\
         - username of key 3: \"bad\\nname\" does not parse (control_char: username must not \
         contain control characters)\n\
         - username \"alice\" is the canonical value of key 1 (\"Alice\"), key 2 (\"alice\")"
    );
}

#[test]
fn a_failed_statement_passes_the_driver_error_through() {
    let error = CanonicalColumnsError::from(DbErr::Custom("driver text".to_owned()));
    assert_eq!(
        error.to_string(),
        "canonicalizing the stored values failed in the database"
    );
    assert!(matches!(DbErr::from(error), DbErr::Custom(text) if text == "driver text"));
}
