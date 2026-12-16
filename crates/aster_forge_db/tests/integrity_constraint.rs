//! A delete an integrity rule refuses is an integrity constraint, by the backend's code alone, on
//! every backend: a `RESTRICT` key (on `SQLite` a trigger-code error, not its foreign-key code), a
//! `NO ACTION` key, a trigger that raises an integrity error, and a real CHECK and NOT NULL. A
//! trigger that raises another class (`PostgreSQL` `P0001`, `MySQL` `45000`) and a missing table
//! are not. The kinds are exact: a key the driver names is a foreign key.

#![cfg(feature = "database-container-tests")]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm::{ConnectionTrait, Database, DatabaseConnection};

/// The classification of `sql`'s failure.
async fn kind_of(db: &impl ConnectionTrait, sql: &str) -> Option<DatabaseErrorKind> {
    DbError::from(db.execute_sql(sql).await.expect_err(sql)).database_error_kind()
}

/// Parents 1 to 4: 1 kept by a `RESTRICT` key (`restrict` is its kind), 2 by a `NO ACTION` key
/// (a foreign key on every backend), 3 by the product's trigger (`trigger` creates it), 4 by a
/// trigger of another class (`other_trigger`, none on `SQLite`). Then a real CHECK, NOT NULL and
/// omitted NOT NULL column without a default (`MySQL` `1364` in strict mode).
async fn refusals(
    db: &DatabaseConnection,
    restrict: DatabaseErrorKind,
    trigger: &[&str],
    other_trigger: &[&str],
) {
    for sql in [
        "CREATE TABLE parents (id INTEGER NOT NULL PRIMARY KEY)",
        "CREATE TABLE restrict_children (parent_id INTEGER NOT NULL, FOREIGN KEY (parent_id) \
         REFERENCES parents (id) ON DELETE RESTRICT)",
        "CREATE TABLE no_action_children (parent_id INTEGER NOT NULL, FOREIGN KEY (parent_id) \
         REFERENCES parents (id) ON DELETE NO ACTION)",
        "CREATE TABLE checked (id INTEGER NOT NULL PRIMARY KEY, amount INTEGER NOT NULL \
         CHECK (amount >= 0), note VARCHAR(8) NOT NULL)",
        "INSERT INTO parents (id) VALUES (1), (2), (3), (4)",
        "INSERT INTO restrict_children (parent_id) VALUES (1)",
        "INSERT INTO no_action_children (parent_id) VALUES (2)",
    ] {
        db.execute_sql(sql).await.expect(sql);
    }
    // MySQL refuses CREATE TRIGGER through the prepared-statement protocol (1295).
    for sql in trigger.iter().chain(other_trigger) {
        db.execute_unprepared_sql(sql, None).await.expect(sql);
    }
    let integrity = Some(DatabaseErrorKind::IntegrityConstraint);
    for (sql, kind, what) in [
        (
            "DELETE FROM parents WHERE id = 1",
            Some(restrict),
            "a RESTRICT key",
        ),
        (
            "DELETE FROM parents WHERE id = 2",
            Some(DatabaseErrorKind::ForeignKeyConstraint),
            "a NO ACTION key",
        ),
        ("DELETE FROM parents WHERE id = 3", integrity, "the trigger"),
        (
            "INSERT INTO checked (id, amount, note) VALUES (1, -1, 'x')",
            integrity,
            "a CHECK",
        ),
        (
            "INSERT INTO checked (id, amount, note) VALUES (2, NULL, 'x')",
            integrity,
            "a NOT NULL",
        ),
        (
            "INSERT INTO checked (id, amount) VALUES (3, 1)",
            integrity,
            "a NOT NULL column omitted, without a default",
        ),
        ("DELETE FROM missing_table", None, "a missing table"),
    ] {
        assert_eq!(kind_of(db, sql).await, kind, "{what}");
    }
    if !other_trigger.is_empty() {
        assert_eq!(
            kind_of(db, "DELETE FROM parents WHERE id = 4").await,
            None,
            "a trigger of another class"
        );
    }
}

// `database-container-tests` brings the network drivers only: the SQLite case needs `sqlite`.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_refusals() {
    let database = aster_forge_test::temp::SqliteTestDatabase::new("integrity-constraint");
    let db = Database::connect(database.url()).await.expect("connect");
    // RAISE(ABORT) is SQLITE_CONSTRAINT_TRIGGER, like the RESTRICT key. Every RAISE is: SQLite
    // has no trigger error of another class.
    refusals(
        &db,
        // SQLITE_CONSTRAINT_TRIGGER, not SQLITE_CONSTRAINT_FOREIGNKEY.
        DatabaseErrorKind::IntegrityConstraint,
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
        DatabaseErrorKind::ForeignKeyConstraint,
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
        DatabaseErrorKind::ForeignKeyConstraint,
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
