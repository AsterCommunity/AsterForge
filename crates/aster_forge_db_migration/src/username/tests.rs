use sea_orm_migration::sea_orm::{ConnectionTrait, Database, DatabaseConnection};

use super::*;

async fn db(create: &str) -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared(create).await.unwrap();
    db
}

async fn usernames(db: &DatabaseConnection) -> Vec<Option<String>> {
    db.query_all_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "SELECT username FROM users ORDER BY id",
    ))
    .await
    .unwrap()
    .iter()
    .map(|row| row.try_get_by_index(0).unwrap())
    .collect()
}

const USERS: &str = "CREATE TABLE users (id INTEGER PRIMARY KEY, username TEXT UNIQUE)";

#[tokio::test]
async fn collisions_fail_before_anything_changes_and_list_every_spelling() {
    let db = db(USERS).await;
    db.execute_unprepared(
        "INSERT INTO users (username) VALUES ('Alice'), ('alice'), ('Bob'), ('ALICE'), \
         ('carol'), ('CAROL')",
    )
    .await
    .unwrap();
    let before = usernames(&db).await;
    let error = canonicalize_username_column(&db, "users", "username")
        .await
        .unwrap_err();
    let UsernameMigrationError::Collisions { collisions } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(
        collisions.groups(),
        [
            vec!["ALICE".to_string(), "Alice".into(), "alice".into()],
            vec!["CAROL".into(), "carol".into()],
        ]
    );
    assert!(
        error
            .to_string()
            .contains("ALICE, Alice, alice; CAROL, carol")
    );
    assert!(matches!(DbErr::from(error), DbErr::Migration(_)));
    assert_eq!(usernames(&db).await, before, "nothing changed");
}

#[tokio::test]
async fn usernames_are_lowercased_once_and_a_rerun_changes_nothing() {
    let db = db(USERS).await;
    db.execute_unprepared(
        "INSERT INTO users (username) VALUES ('Alice'), ('bob'), (NULL), ('CaRoL_1')",
    )
    .await
    .unwrap();
    let first = canonicalize_username_column(&db, "users", "username")
        .await
        .unwrap();
    assert_eq!(
        first,
        UsernameCanonicalization {
            lowercased: 2,
            collation_changed: false
        }
    );
    assert_eq!(
        usernames(&db).await,
        [
            Some("alice".to_string()),
            Some("bob".into()),
            None,
            Some("carol_1".into())
        ]
    );
    let again = canonicalize_username_column(&db, "users", "username")
        .await
        .unwrap();
    assert_eq!(again.lowercased, 0);
}

#[tokio::test]
async fn columns_that_cannot_be_made_exact_or_do_not_exist_are_refused() {
    let nocase =
        db("CREATE TABLE users (id INTEGER PRIMARY KEY, username TEXT COLLATE NOCASE)").await;
    assert!(matches!(
        canonicalize_username_column(&nocase, "users", "username").await,
        Err(UsernameMigrationError::Unsupported { .. })
    ));
    let plain = db(USERS).await;
    assert!(matches!(
        canonicalize_username_column(&plain, "users", "login").await,
        Err(UsernameMigrationError::ColumnNotFound { .. })
    ));
    assert!(matches!(
        canonicalize_username_column(&plain, "accounts", "username").await,
        Err(UsernameMigrationError::ColumnNotFound { .. })
    ));
    for (table, column) in [
        ("users; DROP TABLE users", "username"),
        ("users", "user name"),
        ("", "username"),
    ] {
        assert!(matches!(
            canonicalize_username_column(&plain, table, column).await,
            Err(UsernameMigrationError::InvalidIdentifier)
        ));
    }
}

#[tokio::test]
async fn usernames_lowercasing_cannot_canonicalize_fail_before_anything_changes() {
    let db = db(USERS).await;
    db.execute_unprepared(
        "INSERT INTO users (username) VALUES ('Alice'), ('ADMIN'), ('j\u{f6}rg'), ('\u{130}nci'), \
         (' Bob '), ('tab\t'), ('')",
    )
    .await
    .unwrap();
    let before = usernames(&db).await;
    let error = canonicalize_username_column(&db, "users", "username")
        .await
        .unwrap_err();
    assert!(
        matches!(&error, UsernameMigrationError::NotCanonicalizable { usernames }
        if usernames == &[
            String::new(),
            " Bob ".to_string(),
            "j\u{f6}rg".to_string(),
            "tab\t".to_string(),
            "\u{130}nci".to_string(),
        ]),
        "{error:?}"
    );
    assert_eq!(usernames(&db).await, before, "nothing changed");
    db.execute_unprepared("DELETE FROM users WHERE username NOT IN ('Alice', 'ADMIN')")
        .await
        .unwrap();
    let done = canonicalize_username_column(&db, "users", "username")
        .await
        .unwrap();
    assert_eq!(done.lowercased, 2);
    // ASCII lowercasing, whatever the database locale: ADMIN becomes admin.
    assert_eq!(
        usernames(&db).await,
        [Some("alice".to_string()), Some("admin".into())]
    );
}

/// Only the username column's own collation and the collations of index keys on it count:
/// another column's `NOCASE`, or a `COLLATE` inside a constraint expression, does not block the
/// migration; a `NOCASE` unique index on the column does, even over a `BINARY` column.
#[tokio::test]
async fn only_the_columns_own_and_its_index_collations_count() {
    for create in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, username TEXT UNIQUE, \
         display_name TEXT COLLATE NOCASE)",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, username TEXT COLLATE BINARY UNIQUE \
         CHECK (username <> 'x' COLLATE NOCASE))",
        "CREATE TABLE \"users\" (\"id\" INTEGER PRIMARY KEY, [username] VARCHAR(64) UNIQUE, \
         note TEXT DEFAULT 'a, b' COLLATE RTRIM)",
    ] {
        let db = db(create).await;
        assert!(
            canonicalize_username_column(&db, "users", "username")
                .await
                .is_ok(),
            "{create}"
        );
    }
    for create in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, \"username\" TEXT COLLATE \"RTRIM\")",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, username TEXT); \
         CREATE UNIQUE INDEX idx_users_username ON users (username COLLATE NOCASE)",
    ] {
        let db = db(create).await;
        assert!(
            matches!(
                canonicalize_username_column(&db, "users", "username").await,
                Err(UsernameMigrationError::Unsupported { .. })
            ),
            "{create}"
        );
    }
}

#[test]
fn the_declared_collation_is_read_from_the_columns_own_definition() {
    for (create, expected) in [
        ("CREATE TABLE t (a TEXT, username TEXT)", None),
        (
            "CREATE TABLE t (username TEXT COLLATE nocase, b TEXT)",
            Some("nocase"),
        ),
        (
            "CREATE TABLE t (a TEXT COLLATE NOCASE, username TEXT)",
            None,
        ),
        (
            "CREATE TABLE t (`username` TEXT COLLATE [RTRIM])",
            Some("RTRIM"),
        ),
        (
            "CREATE TABLE t (username TEXT CHECK (username = lower(username) COLLATE NOCASE))",
            None,
        ),
        (
            "CREATE TABLE t (\"user\"\"name\" TEXT COLLATE x, username TEXT)",
            None,
        ),
    ] {
        assert_eq!(
            sqlite_declared_collation(create, "username").as_deref(),
            expected,
            "{create}"
        );
    }
}
