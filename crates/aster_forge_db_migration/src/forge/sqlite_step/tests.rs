use aster_forge_db::ExecuteSql as _;
use aster_forge_test::database::TestDatabase;

use super::{ForeignKeyEnforcement, ForgeMigrationsError, ensure_off};

/// The run refuses a migration connection that enforces foreign keys: one the pool opened after
/// `ForeignKeysOff::begin` turned them off on its predecessor.
#[tokio::test]
async fn a_connection_that_enforces_foreign_keys_is_refused() {
    let database = TestDatabase::sqlite("sqlite-step-unit");
    let db = database.connect().await;
    db.execute_sql("PRAGMA foreign_keys = ON")
        .await
        .expect("foreign keys on");

    let error = ensure_off(&db).await.expect_err("enforcing");
    assert!(
        matches!(
            error,
            ForgeMigrationsError::SqliteForeignKeyState {
                requested: ForeignKeyEnforcement::Off
            }
        ),
        "{error:?}"
    );

    db.execute_sql("PRAGMA foreign_keys = OFF")
        .await
        .expect("foreign keys off");
    ensure_off(&db).await.expect("not enforcing");
    drop(db);
    database.cleanup().await;
}
