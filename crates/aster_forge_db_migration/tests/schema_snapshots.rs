//! The release schema snapshots of the sets this crate still holds (`schema/<backend>/<table>.sql`,
//! #169): each table matches its snapshot, and released entries never change. `PostgreSQL` and
//! `MySQL` need `database-container-tests`. Regenerate with
//! `ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1` (released schemas are never rewritten).

#[cfg_attr(
    not(feature = "database-container-tests"),
    expect(
        dead_code,
        reason = "the container databases are used with database-container-tests"
    )
)]
mod common;

use std::path::Path;

use aster_forge_db_migration::ForgeMigrationSet;
use aster_forge_db_migration::test_support::assert_schema_snapshot;
use aster_forge_test::temp::TestTempDir;
use sea_orm_migration::sea_orm::Database;

/// Every set this crate holds; a snapshot of any other table is a removed one.
fn sets() -> [ForgeMigrationSet; 2] {
    [
        aster_forge_db_migration::runtime_lease_migrations(),
        aster_forge_db_migration::system_config_migrations(),
    ]
}

fn directory() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/schema"))
}

#[tokio::test]
async fn sqlite_schema_snapshots() {
    let files = TestTempDir::new("schema-snapshot");
    let current = Database::connect(common::sqlite_options(&files, "current.db"))
        .await
        .expect("sqlite");
    let released = Database::connect(common::sqlite_options(&files, "released.db"))
        .await
        .expect("sqlite");
    assert_schema_snapshot(&current, &released, sets(), directory()).await;
    current.close().await.expect("close");
    released.close().await.expect("close");
}

#[cfg(feature = "database-container-tests")]
async fn container_schema_snapshots(postgres: bool) {
    let mut handles = Vec::new();
    for _ in 0..2 {
        handles.push(if postgres {
            common::TestDatabase::postgres("schema_snapshot").await
        } else {
            common::TestDatabase::mysql("schema_snapshot").await
        });
    }
    let current = handles[0].connect().await;
    let released = handles[1].connect().await;
    assert_schema_snapshot(&current, &released, sets(), directory()).await;
    current.close().await.expect("close");
    released.close().await.expect("close");
    for handle in handles {
        handle.cleanup().await;
    }
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_schema_snapshots() {
    container_schema_snapshots(true).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_snapshots() {
    container_schema_snapshots(false).await;
}
