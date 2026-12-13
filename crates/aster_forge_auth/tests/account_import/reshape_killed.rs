//! The adoption killed after every step (M11, R4): the account import and the reshape, each its
//! own recorded migration, called here as each migration's `up` calls them. After a kill the old
//! version starts if no adoption migration is recorded yet (it finds its users with their
//! passwords and changes one), then a second upgrade runs the migrations not recorded and ends
//! where an uninterrupted adoption ends.
#![expect(clippy::future_not_send, reason = "test code: a panic fails the test")]

use aster_forge_auth::ACCOUNT_PROFILES_TABLE;
use aster_forge_auth::accounts::import::ReshapeOutcome;

use super::reshape::{create_children, seed_family};
use super::reshape_edges::adopted_schema;
use super::*;

/// Every pause point of the adoption, in order, and whether it lies in the reshape (the account
/// import's migration is recorded by then).
const STEPS: [(&str, Import); 6] = [
    ("account_import.emptied", Import::Pending),
    ("account_import.copied", Import::Pending),
    ("account_import.committed", Import::Pending),
    ("account_reshape.columns_dropped", Import::Recorded),
    ("account_reshape.checks_off", Import::Recorded),
    ("account_reshape.counter_dropped", Import::Recorded),
];

/// Whether the import's migration was recorded when the kill came (it was, for a kill in the
/// reshape).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Import {
    Pending,
    Recorded,
}

/// One connection, as a product migration runs on: on `SQLite` with foreign key enforcement
/// off, as `run_product_migrations` runs it.
async fn migration_connection(database: &TestDatabase) -> DatabaseConnection {
    let one = independent_connections(database, 1).await.remove(0);
    if one.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
        execute(&one, "PRAGMA foreign_keys = OFF").await;
    }
    one
}

/// The adoption's two migrations, the first skipped when recorded.
async fn adopt(db: &DatabaseConnection, recorded: Import) {
    let manager = SchemaManager::new(db);
    if recorded == Import::Pending {
        import(Shape::Drive)
            .run(&manager)
            .await
            .expect("the account import");
    }
    assert_eq!(
        import(Shape::Drive)
            .reshape(&manager)
            .await
            .expect("the reshape"),
        ReshapeOutcome::Reshaped
    );
}

/// What an adoption leaves: every account, every profile with its role, the children.
async fn outcome(db: &DatabaseConnection) -> (Vec<(i64, String)>, Vec<(i64, String)>, i64, i64) {
    let pairs = async |sql: String| {
        db.query_all_raw(Statement::from_string(db.get_database_backend(), sql))
            .await
            .expect("rows")
            .iter()
            .map(|row| {
                (
                    row.try_get_by_index::<i64>(0).expect("id"),
                    row.try_get_by_index::<String>(1).expect("text"),
                )
            })
            .collect::<Vec<_>>()
    };
    (
        pairs(format!("SELECT id, username FROM {TABLE} ORDER BY id")).await,
        pairs(format!(
            "SELECT id, role FROM {ACCOUNT_PROFILES_TABLE} ORDER BY id"
        ))
        .await,
        scalar::<i64>(db, "SELECT COUNT(*) FROM files")
            .await
            .expect("files"),
        scalar::<i64>(db, "SELECT COUNT(*) FROM shares")
            .await
            .expect("shares"),
    )
}

/// Killed at each step, then the old version (when it may start), then a second upgrade: the
/// result is the uninterrupted one, with the old version's rename carried over when it ran.
pub(super) async fn an_adoption_killed_at_any_step_completes(backend: Backend) {
    let expected = {
        let (database, db) = open(backend, Shape::Drive).await;
        create_children(&db).await;
        seed_family(&db).await;
        let migration = migration_connection(&database).await;
        adopt(&migration, Import::Pending).await;
        migration.close().await.expect("close");
        let schema = adopted_schema(&db).await;
        close(database, db).await;
        schema
    };
    for (step, recorded) in STEPS {
        let (database, db) = open(backend, Shape::Drive).await;
        if step == "account_reshape.checks_off"
            && db.get_database_backend() != sea_orm::DatabaseBackend::MySql
        {
            close(database, db).await;
            continue;
        }
        create_children(&db).await;
        seed_family(&db).await;
        let migration = migration_connection(&database).await;

        let task_db = migration.clone();
        killed_at(step, async move { adopt(&task_db, Import::Pending).await }).await;
        // The killed transaction's rollback goes out with the connection's next statement.
        assert_eq!(
            scalar::<String>(&migration, "SELECT 'flushed'")
                .await
                .as_deref(),
            Some("flushed")
        );

        // Before the import's migration is recorded the old version starts: its users still have
        // their passwords, and it renames one.
        let old_version_ran = recorded == Import::Pending;
        if old_version_ran {
            assert_eq!(
                scalar::<String>(
                    &db,
                    &format!("SELECT password_hash FROM {USERS} WHERE id = 1")
                )
                .await,
                Some("$argon2id$hash-of-1".to_owned()),
                "the old version finds its users after a kill at {step}"
            );
            execute(
                &db,
                &format!("UPDATE {USERS} SET username = 'annie' WHERE id = 1"),
            )
            .await;
        }
        adopt(&migration, recorded).await;
        let expected_name = if old_version_ran { "annie" } else { "anna" };
        assert_eq!(
            outcome(&db).await,
            (
                vec![(1, expected_name.to_owned()), (2, "bert".to_owned())],
                vec![(1, "admin".to_owned()), (2, "user".to_owned())],
                1,
                1
            ),
            "after a kill at {step}"
        );
        for (expected, found) in expected.iter().zip(adopted_schema(&db).await.iter()) {
            assert_eq!(
                expected.diff(found),
                "",
                "{} after a kill at {step}",
                expected.table()
            );
        }
        // The product's keys followed the rename: a new file of a profile is accepted.
        assert!(
            db.execute_sql("INSERT INTO files (id, owner_id) VALUES (11, 2)")
                .await
                .is_ok(),
            "the children's keys name the profile table after a kill at {step}"
        );
        migration.close().await.expect("close");
        close(database, db).await;
    }
}
