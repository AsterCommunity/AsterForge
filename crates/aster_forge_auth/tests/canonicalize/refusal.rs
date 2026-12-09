//! Refusals: every offender listed, nothing changed in either table; typed schema errors.

#[cfg(feature = "database-container-tests")]
use aster_forge_db_migration::{ByteExactColumnsError, ByteExactProblem};
use aster_forge_validation::ValidationErrorKind;

use super::*;

type Listed = (
    Vec<(&'static str, &'static str, i64, String, ValidationErrorKind)>,
    Vec<(&'static str, &'static str, String, Vec<(i64, String)>)>,
);

/// The refusal's lists, comparable: (table, column, key, stored, kind) per unparsable value and
/// (table, column, canonical, rows) per collision.
fn listed(error: &CanonicalColumnsError) -> Listed {
    let CanonicalColumnsError::Refused {
        unparsable,
        collisions,
    } = error
    else {
        panic!("{error:?}");
    };
    (
        unparsable
            .iter()
            .map(|value| {
                (
                    value.table,
                    value.column,
                    value.key,
                    value.stored.clone(),
                    value.problem.kind(),
                )
            })
            .collect(),
        collisions
            .iter()
            .map(|collision| {
                (
                    collision.table,
                    collision.column,
                    collision.canonical.clone(),
                    collision
                        .rows
                        .iter()
                        .map(|row| (row.key, row.stored.clone()))
                        .collect(),
                )
            })
            .collect(),
    )
}

/// `check` and `run` refuse alike: the same lists, and `check` changes nothing (rows, and on
/// `MySQL` the catalog). Returns `run`'s error.
async fn refused_alike(
    db: &DatabaseConnection,
    columns: &CanonicalColumns,
) -> CanonicalColumnsError {
    let stored = (users(db).await, claims(db).await);
    let catalogs = mysql_catalogs(db).await;
    let checked = columns
        .check(&SchemaManager::new(db))
        .await
        .expect_err("check refuses");
    assert_eq!(
        (users(db).await, claims(db).await),
        stored,
        "check writes nothing"
    );
    assert_eq!(mysql_catalogs(db).await, catalogs, "check alters nothing");
    let error = run(db, columns).await.expect_err("run refuses");
    assert_eq!(
        listed(&checked),
        listed(&error),
        "check lists what run lists"
    );
    error
}

/// Uniqueness comes from the declarations, never from the catalog: with the pending-address index
/// dropped (as an upgrade might do before canonicalizing), two rows holding one address are
/// refused by `check` when the column is declared `unique`, and pass when it is declared
/// `column`. Nothing changes either way.
pub(super) async fn declarations_decide_uniqueness_not_the_catalog(backend: Backend) {
    let database = new_drive_database(backend).await;
    let db = &database.db;
    let drop_index = if backend_is_mysql(db) {
        "DROP INDEX idx_users_pending_email ON users"
    } else {
        "DROP INDEX idx_users_pending_email"
    };
    db.execute_sql(drop_index).await.expect("drop the index");
    for (id, username, email) in [
        (1, "alice", "alice@example.com"),
        (2, "bob1", "bob@example.com"),
    ] {
        try_insert_user(db, id, username, email, Some("p@example.com"))
            .await
            .expect("no unique index any more");
    }
    let stored = users(db).await;
    let catalogs = mysql_catalogs(db).await;
    let pending = |table: CanonicalTable| CanonicalColumns::new().table(table);
    let error =
        pending(CanonicalTable::new("users", "id").unique("pending_email", CanonicalForm::Email))
            .check(&SchemaManager::new(db))
            .await
            .expect_err("declared unique");
    let (unparsable, collisions) = listed(&error);
    assert!(unparsable.is_empty(), "{unparsable:?}");
    assert_eq!(
        collisions,
        [(
            "users",
            "pending_email",
            "p@example.com".to_owned(),
            vec![
                (1, "p@example.com".to_owned()),
                (2, "p@example.com".to_owned())
            ]
        )]
    );
    pending(CanonicalTable::new("users", "id").column("pending_email", CanonicalForm::Email))
        .check(&SchemaManager::new(db))
        .await
        .expect("declared repeatable");
    assert_eq!(users(db).await, stored);
    assert_eq!(mysql_catalogs(db).await, catalogs);
    database.cleanup().await;
}

/// Unparsable values and canonical values shared in a unique column, in either table, are all
/// listed, and nothing changes in either table: not the rows (users 5 and 6 alone would be
/// rewritten), and on `MySQL` not the collation, since the DDL runs only after the check. A
/// leading space survives `MySQL`'s padding collation, so ` bob-2` and `Bob-2` coexist on every
/// backend. A stale claim colliding with a live one is enough to refuse the users table too.
/// Once the operator fixes the listed rows, the run goes through.
pub(super) async fn offenders_of_both_tables_are_listed_and_nothing_changes(backend: Backend) {
    let database = new_drive_database(backend).await;
    let db = &database.db;
    add_user(db, 1, "Alice Smith", "alice@example.com", None).await;
    add_user(db, 2, " bob-2", "bob@example.com", None).await;
    add_user(db, 3, "Bob-2", "b2@example.com", Some("not an address")).await;
    add_user(db, 4, "abc", "abc@example.com", None).await;
    add_user(db, 5, "Erin", "Erin@Example.com", None).await;
    add_user(db, 6, "grace", "grace@example.com", None).await;
    insert_claim(db, 50, 6, " grace@example.com", "pending_email").await;
    let snapshot = (users(db).await, claims(db).await);
    let catalogs = mysql_catalogs(db).await;

    let error = refused_alike(db, &drive()).await;
    let (unparsable, collisions) = listed(&error);
    assert_eq!(
        unparsable,
        [
            (
                "users",
                "username",
                1,
                "Alice Smith".to_owned(),
                ValidationErrorKind::ForbiddenChar
            ),
            (
                "users",
                "username",
                4,
                "abc".to_owned(),
                ValidationErrorKind::TooShort
            ),
            (
                "users",
                "pending_email",
                3,
                "not an address".to_owned(),
                ValidationErrorKind::Malformed
            ),
            (
                "user_email_claims",
                "email",
                6,
                "not an address".to_owned(),
                ValidationErrorKind::Malformed
            ),
        ]
    );
    assert_eq!(
        collisions,
        [
            (
                "users",
                "username",
                "bob-2".to_owned(),
                vec![(2, " bob-2".to_owned()), (3, "Bob-2".to_owned())]
            ),
            (
                "user_email_claims",
                "email",
                "grace@example.com".to_owned(),
                vec![
                    (11, "grace@example.com".to_owned()),
                    (50, " grace@example.com".to_owned())
                ]
            ),
        ]
    );
    assert_eq!(
        (users(db).await, claims(db).await),
        snapshot,
        "no row changed"
    );
    assert_eq!(mysql_catalogs(db).await, catalogs, "no column was altered");

    the_operator_fixes_the_rows_and_starts_again(db).await;
    database.cleanup().await;
}

/// The fix of `offenders_of_both_tables_are_listed_and_nothing_changes`: the operator renames
/// and corrects the listed rows, then starts again, and the run goes through.
async fn the_operator_fixes_the_rows_and_starts_again(db: &DatabaseConnection) {
    for sql in [
        "UPDATE users SET username = 'alice-smith' WHERE id = 1",
        "UPDATE users SET username = 'bob-3' WHERE id = 2",
        "UPDATE users SET pending_email = NULL WHERE id = 3",
        "DELETE FROM user_email_claims WHERE id IN (6, 50)",
        "UPDATE users SET username = 'abcd' WHERE id = 4",
    ] {
        db.execute_sql(sql).await.expect("fix");
    }
    run(db, &drive())
        .await
        .expect("the fixed tables go through");
    assert_eq!(
        users(db).await,
        [
            user(1, "alice-smith", "alice@example.com", None),
            user(2, "bob-3", "bob@example.com", None),
            user(3, "bob-2", "b2@example.com", None),
            user(4, "abcd", "abc@example.com", None),
            user(5, "erin", "erin@example.com", None),
            user(6, "grace", "grace@example.com", None),
        ]
    );
    assert_eq!(
        claims(db)
            .await
            .iter()
            .map(|claim| claim.2.as_str())
            .collect::<Vec<_>>(),
        [
            "alice@example.com",
            "bob@example.com",
            "b2@example.com",
            "abc@example.com",
            "erin@example.com",
            "grace@example.com",
        ]
    );
}

/// Two pending addresses that differ only in case (on `MySQL`, whose folding unique index never
/// held case twins, by a leading space) share a canonical value: the run refuses and lists them,
/// in `users.pending_email` and in the claims, instead of failing on the unique index halfway
/// through the rewrite.
pub(super) async fn a_pending_twin_is_refused_not_a_unique_failure(backend: Backend) {
    let database = new_drive_database(backend).await;
    let db = &database.db;
    let twin = if backend_is_mysql(db) {
        " p@example.com"
    } else {
        "P@Example.com"
    };
    add_user(db, 1, "alice", "alice@example.com", Some(twin)).await;
    add_user(db, 2, "bob1", "bob@example.com", Some("p@example.com")).await;
    let snapshot = (users(db).await, claims(db).await);
    let catalogs = mysql_catalogs(db).await;

    let error = refused_alike(db, &drive()).await;
    let (unparsable, collisions) = listed(&error);
    assert!(unparsable.is_empty(), "{unparsable:?}");
    assert_eq!(
        collisions,
        [
            (
                "users",
                "pending_email",
                "p@example.com".to_owned(),
                vec![(1, twin.to_owned()), (2, "p@example.com".to_owned())]
            ),
            (
                "user_email_claims",
                "email",
                "p@example.com".to_owned(),
                vec![(2, twin.to_owned()), (4, "p@example.com".to_owned())]
            ),
        ]
    );
    assert_eq!((users(db).await, claims(db).await), snapshot);
    assert_eq!(mysql_catalogs(db).await, catalogs);
    database.cleanup().await;
}

/// A missing table or column is a typed error; so is a key that is not a single-column primary
/// key or unique index (`user_id` is only part of a composite unique index, `kind` of none), and
/// a name that is not a plain identifier is refused before any statement.
pub(super) async fn keys_and_missing_schema_are_refused(backend: Backend) {
    let database = new_drive_database(backend).await;
    let db = &database.db;
    // The database also carries Forge's migration history, as a product's does when its
    // migration calls the helper.
    aster_forge_db_migration::run_product_migrations::<super::database_support::NoProduct>(
        db,
        aster_forge_db_migration::ForgeMigrations::new(),
        &super::database_support::lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("Forge's history");
    add_user(db, 1, "Alice", "alice@example.com", None).await;
    let one = |table: CanonicalTable| CanonicalColumns::new().table(table);
    let cases = [
        (
            one(CanonicalTable::new("accounts", "id").unique("username", USERNAME)),
            "TableMissing",
        ),
        (
            one(CanonicalTable::new("users", "id").unique("login", USERNAME)),
            "ColumnMissing login",
        ),
        (
            one(CanonicalTable::new("users", "uid").unique("username", USERNAME)),
            "ColumnMissing uid",
        ),
        (
            one(CanonicalTable::new("user_email_claims", "user_id")
                .unique("email", CanonicalForm::Email)),
            "KeyNotUnique user_id",
        ),
        (
            one(CanonicalTable::new("user_email_claims", "kind")
                .unique("email", CanonicalForm::Email)),
            "KeyNotUnique kind",
        ),
        (
            one(CanonicalTable::new("users; DROP TABLE users", "id").unique("username", USERNAME)),
            "InvalidName",
        ),
    ];
    for (columns, expected) in cases {
        let error = run(db, &columns).await.expect_err(expected);
        let found = match &error {
            CanonicalColumnsError::TableMissing { table: "accounts" } => "TableMissing".to_owned(),
            CanonicalColumnsError::ColumnMissing {
                table: "users",
                column,
            } => format!("ColumnMissing {column}"),
            CanonicalColumnsError::KeyNotUnique {
                table: "user_email_claims",
                key,
            } => format!("KeyNotUnique {key}"),
            CanonicalColumnsError::InvalidName { .. } => "InvalidName".to_owned(),
            other => format!("{other:?}"),
        };
        assert_eq!(found, expected);
    }
    // The real keys pass the check: the users' and the claims' primary keys.
    run(db, &drive()).await.expect("primary keys");
    assert_eq!(
        users(db).await,
        [user(1, "alice", "alice@example.com", None)]
    );
    database.cleanup().await;
}

/// NFC can lengthen an address: `\u{958}@x.co` is 6 characters stored and 7 canonical. In a
/// varchar(6) the canonical value would not fit (non-strict `MySQL` would truncate it), so the
/// run refuses with `TooLong` before changing anything; in a varchar(7) it fits.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_value_too_long_once_canonical_is_refused(backend: Backend) {
    let database = Fixture::open(backend).await;
    let db = &database.db;
    for (table, length) in [("short_handles", 6), ("handles", 7)] {
        let manager = SchemaManager::new(db);
        manager
            .create_table(
                Table::create()
                    .table(Alias::new(table))
                    .col(big_integer_primary_key(Alias::new("id")))
                    .col(
                        ColumnDef::new(Alias::new("email"))
                            .string_len(length)
                            .not_null()
                            .unique_key(),
                    )
                    .to_owned(),
            )
            .await
            .expect("create");
        db.execute_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            format!(
                "INSERT INTO {table} (id, email) VALUES ({})",
                placeholders(db.get_database_backend(), 2)
            ),
            [1_i64.into(), "\u{958}@x.co".into()],
        ))
        .await
        .expect("insert");
    }
    let handles = |table| {
        CanonicalColumns::new()
            .table(CanonicalTable::new(table, "id").unique("email", CanonicalForm::Email))
    };
    let error = run(db, &handles("short_handles"))
        .await
        .expect_err("too long");
    let (unparsable, collisions) = listed(&error);
    assert_eq!(
        unparsable,
        [(
            "short_handles",
            "email",
            1,
            "\u{958}@x.co".to_owned(),
            ValidationErrorKind::TooLong
        )]
    );
    assert!(collisions.is_empty(), "{collisions:?}");
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM short_handles WHERE email = '\u{958}@x.co'"
        )
        .await,
        1
    );
    let outcome = run(db, &handles("handles")).await.expect("fits");
    assert_eq!(outcome.rewritten_rows, 1);
    database.cleanup().await;
}

/// A `MySQL` column `ByteExactColumns` cannot alter (here not `utf8mb4`, or not a string) is
/// refused before anything changes.
#[cfg(feature = "database-container-tests")]
pub(super) async fn mysql_columns_it_cannot_rewrite_are_refused(backend: Backend) {
    let database = new_drive_database(backend).await;
    let db = &database.db;
    for sql in [
        "ALTER TABLE users ADD COLUMN nickname varchar(64) CHARACTER SET latin1 NULL",
        "ALTER TABLE users ADD COLUMN handle int NULL",
    ] {
        db.execute_sql(sql).await.expect("add a column");
    }
    add_user(db, 1, "Alice", "alice@example.com", None).await;
    let snapshot = (users(db).await, claims(db).await);
    let catalogs = mysql_catalogs(db).await;
    for (column, problem) in [
        ("nickname", ByteExactProblem::NotUtf8mb4),
        ("handle", ByteExactProblem::NotAString),
    ] {
        let columns = CanonicalColumns::new().table(
            // `username` and `email` share the FULLTEXT index, so they are listed together.
            CanonicalTable::new("users", "id")
                .unique("username", USERNAME)
                .unique("email", CanonicalForm::Email)
                .column(column, USERNAME),
        );
        let error = run(db, &columns).await.expect_err("refused");
        assert!(
            matches!(
                error,
                CanonicalColumnsError::ByteExact(ByteExactColumnsError::Unsupported {
                    table: "users",
                    column: refused,
                    problem: found,
                }) if refused == column && found == problem
            ),
            "{error:?}"
        );
        // The operator reads the table, the column and the problem.
        let DbErr::Migration(report) = DbErr::from(error) else {
            panic!("a refusal becomes DbErr::Migration");
        };
        assert_eq!(
            report,
            format!("MySQL column users.{column} cannot be made byte-exact: {problem}")
        );
    }
    assert_eq!((users(db).await, claims(db).await), snapshot);
    assert_eq!(mysql_catalogs(db).await, catalogs);
    database.cleanup().await;
}
