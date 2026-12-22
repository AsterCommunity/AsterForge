//! `retention::delete_in_batches` against real servers: when every row of the oldest batch is
//! held by another transaction, the call ends after that batch instead of selecting the held head
//! again. `SQLite` has one writer connection and a held writer lock blocks every writer, so this
//! runs on `PostgreSQL` and `MySQL`; `cutoff` is unit-tested in the module.

#![cfg(feature = "database-container-tests")]
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_db::DatabaseConfig;
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::retention::delete_in_batches;
use aster_forge_db::testing::interleave::{InterleaveError, Scenario};
use aster_forge_db::transaction;
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm::{ColumnTrait as _, Condition, ConnectionTrait as _, DatabaseConnection, Statement};

mod entry {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "retention_entries")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub at: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

use entry::{Column, Entity};

fn suite() -> TestContainerSuite {
    TestContainerSuite::new("asterforge-db-retention")
}

async fn pool(url: &str) -> DatabaseConnection {
    DatabaseConfig {
        url: url.into(),
        pool_size: 4,
        retry_count: 0,
    }
    .opener()
    .open()
    .await
    .expect("test database should connect")
    .writer()
    .clone()
}

async fn seed(db: &DatabaseConnection) {
    db.execute_sql("CREATE TABLE retention_entries (id BIGINT PRIMARY KEY, at BIGINT NOT NULL)")
        .await
        .expect("create table");
    db.execute_sql("INSERT INTO retention_entries (id, at) VALUES (1, 0), (2, 0), (3, 0)")
        .await
        .expect("seed rows");
}

async fn count(db: &DatabaseConnection) -> i64 {
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) FROM retention_entries",
        ))
        .await
        .expect("count query")
        .expect("count row");
    row.try_get_by_index(0).expect("count")
}

/// All three expired rows are held by `holder`: the cleanup selects the head batch, skips every
/// held row, deletes nothing and ends the call. The armed pause point proves the batch ran once
/// and the held head was not selected again; once released, the next call deletes them.
async fn held_head_ends_the_call(db: &DatabaseConnection, holder: &DatabaseConnection) {
    let holding = transaction::begin_write(holder).await.expect("begin");
    holding
        .execute_sql("SELECT id FROM retention_entries ORDER BY at, id FOR UPDATE")
        .await
        .expect("hold all rows");

    let scenario = Scenario::new().with_timeout(Duration::from_secs(5));
    let deleted = scenario.arm("retention.batch.deleted").expect("arm");
    let cleanup_db = db.clone();
    let cleanup = scenario.spawn("cleanup", async move {
        delete_in_batches::<Entity>(
            &cleanup_db,
            &[Column::At, Column::Id],
            || Condition::all().add(Column::At.lte(1)),
            NonZeroU32::new(10).expect("limit"),
        )
        .await
    });

    let paused = deleted.reached().await.expect("the held head batch ran");
    assert_eq!(paused.task(), "cleanup");
    assert_eq!(deleted.hits(), 1);
    paused.release();

    match deleted.reached().await {
        Ok(again) => {
            let hit = again.hit();
            again.release();
            panic!("the held head was selected again (hit {hit}) instead of ending the call");
        }
        Err(InterleaveError::Unreachable { .. }) => {}
        Err(other) => panic!("waiting for a second batch failed: {other:?}"),
    }
    let removed = cleanup.join().await.expect("cleanup task").expect("delete");
    assert_eq!(removed, 0);
    assert_eq!(deleted.hits(), 1, "one batch ended the call");
    assert_eq!(count(db).await, 3, "held rows stay for the next call");

    transaction::rollback(holding).await.expect("release");
    let removed = delete_in_batches::<Entity>(
        db,
        &[Column::At, Column::Id],
        || Condition::all().add(Column::At.lte(1)),
        NonZeroU32::new(10).expect("limit"),
    )
    .await
    .expect("next call");
    assert_eq!(removed, 3, "the freed rows go on the next call");
}

#[tokio::test]
async fn postgres_held_head_ends_the_call() {
    let container = PostgresTestContainer::start(&suite()).await;
    let database = container.create_database("forge_retention").await;
    let db = pool(database.url()).await;
    seed(&db).await;
    let holder = pool(database.url()).await;
    held_head_ends_the_call(&db, &holder).await;
    holder.close().await.expect("close holder");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_held_head_ends_the_call() {
    let container = MysqlTestContainer::start(&suite()).await;
    let name = format!("forge_retention_{}", uuid::Uuid::new_v4().simple());
    container.create_shared_database(&name).await;
    let db = pool(&container.database_url(&name)).await;
    seed(&db).await;
    let holder = pool(&container.database_url(&name)).await;
    held_head_ends_the_call(&db, &holder).await;
    holder.close().await.expect("close holder");
    db.close().await.expect("close");
    container.drop_shared_database(&name).await;
}
