//! A delete an integrity rule refuses is an integrity constraint, by the backend's code alone, on
//! every backend: a `RESTRICT` key (on `SQLite` a trigger-code error, not its foreign-key code), a
//! `NO ACTION` key, and a trigger that raises an integrity error. A trigger that raises another
//! class (`PostgreSQL` `P0001`, `MySQL` `45000`) and a missing table are not.

#![cfg(feature = "database-container-tests")]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_test::temp::SqliteTestDatabase;
use sea_orm::{ConnectionTrait, Database, DatabaseConnection};

/// The classification of `sql`'s failure.
async fn kind_of(db: &impl ConnectionTrait, sql: &str) -> Option<DatabaseErrorKind> {
    DbError::from(db.execute_sql(sql).await.expect_err(sql)).database_error_kind()
}

/// Parents 1 to 4: 1 kept by a `RESTRICT` key, 2 by a `NO ACTION` key, 3 by the product's
/// trigger (`trigger` creates it), 4 by a trigger of another class (`other_trigger`, none on
/// `SQLite`).
async fn refusals(db: &DatabaseConnection, trigger: &[&str], other_trigger: &[&str]) {
    for sql in [
        "CREATE TABLE parents (id INTEGER NOT NULL PRIMARY KEY)",
        "CREATE TABLE restrict_children (parent_id INTEGER NOT NULL, FOREIGN KEY (parent_id) \
         REFERENCES parents (id) ON DELETE RESTRICT)",
        "CREATE TABLE no_action_children (parent_id INTEGER NOT NULL, FOREIGN KEY (parent_id) \
         REFERENCES parents (id) ON DELETE NO ACTION)",
        "INSERT INTO parents (id) VALUES (1), (2), (3), (4)",
        "INSERT INTO restrict_children (parent_id) VALUES (1)",
        "INSERT INTO no_action_children (parent_id) VALUES (2)",
    ]
    .iter()
    .chain(trigger)
    .chain(other_trigger)
    {
        db.execute_sql(sql).await.expect(sql);
    }
    for (id, what) in [
        (1, "a RESTRICT key"),
        (2, "a NO ACTION key"),
        (3, "the trigger"),
    ] {
        let kind = kind_of(db, &format!("DELETE FROM parents WHERE id = {id}")).await;
        assert!(
            kind.is_some_and(DatabaseErrorKind::is_integrity_constraint),
            "{what}: {kind:?}"
        );
    }
    if !other_trigger.is_empty() {
        assert_eq!(
            kind_of(db, "DELETE FROM parents WHERE id = 4").await,
            None,
            "a trigger of another class"
        );
    }
    assert_eq!(kind_of(db, "DELETE FROM missing_table").await, None);
}

#[tokio::test]
async fn sqlite_refusals() {
    let database = SqliteTestDatabase::new("integrity-constraint");
    let db = Database::connect(database.url()).await.expect("connect");
    // RAISE(ABORT) is SQLITE_CONSTRAINT_TRIGGER, like the RESTRICT key. Every RAISE is: SQLite
    // has no trigger error of another class.
    refusals(
        &db,
        &[
            "CREATE TRIGGER keep_three BEFORE DELETE ON parents WHEN OLD.id = 3 \
           BEGIN SELECT RAISE(ABORT, 'kept'); END",
        ],
        &[],
    )
    .await;
    db.close().await.expect("close");
}

#[tokio::test]
async fn postgres_refusals() {
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("asterforge-db-integrity")).await;
    let database = container.create_database("integrity_constraint").await;
    let db = Database::connect(database.url()).await.expect("connect");
    let trigger = |name: &str, id: u8, raise: &str| {
        [
            format!(
                "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 IF OLD.id = {id} THEN {raise}; END IF; RETURN OLD; END $$"
            ),
            format!(
                "CREATE TRIGGER {name} BEFORE DELETE ON parents FOR EACH ROW EXECUTE FUNCTION \
                 {name}()"
            ),
        ]
    };
    let integrity = trigger(
        "keep_three",
        3,
        "RAISE EXCEPTION 'kept' USING ERRCODE = '23000'",
    );
    // No ERRCODE: P0001 raise_exception, not class 23.
    let other = trigger("keep_four", 4, "RAISE EXCEPTION 'kept'");
    refusals(
        &db,
        &integrity.iter().map(String::as_str).collect::<Vec<_>>(),
        &other.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_refusals() {
    let container =
        MysqlTestContainer::start(&TestContainerSuite::new("asterforge-db-integrity")).await;
    let database = container
        .create_database(&format!(
            "forge_integrity_{}",
            uuid::Uuid::new_v4().simple()
        ))
        .await;
    let db = database.connect().await;
    // SIGNAL SQLSTATE '23000' is 1644 ER_SIGNAL_EXCEPTION with class 23; '45000' is the usual
    // user-defined class.
    refusals(
        &db,
        &[
            "CREATE TRIGGER keep_three BEFORE DELETE ON parents FOR EACH ROW BEGIN \
           IF OLD.id = 3 THEN SIGNAL SQLSTATE '23000' SET MESSAGE_TEXT = 'kept'; END IF; END",
        ],
        &[
            "CREATE TRIGGER keep_four BEFORE DELETE ON parents FOR EACH ROW BEGIN \
           IF OLD.id = 4 THEN SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'kept'; END IF; END",
        ],
    )
    .await;
    db.close().await.expect("close");
    database.cleanup().await;
}
