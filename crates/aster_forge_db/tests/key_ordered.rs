//! `lock::KeyOrdered` against real servers (#543): two writers that select the same rows in
//! opposite orders queue for the first key instead of deadlocking, and the one waiting holds no
//! other row; a `SKIP LOCKED` writer passes a held row without waiting; the recheck is decided
//! under the lock, after the holder's change; a key read after a plain read and a wait sees what
//! the awaited writer committed (#799). The `SQLite` side is in the module's unit tests.

#![cfg(feature = "database-container-tests")]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::lock::{KeyOrdered, LockedOne, LockingSelect as _};
use aster_forge_db::testing::lock_wait::{Session, short_lock_waits, wait_for_lock_waiter};
use aster_forge_db::transaction::{self, with_transaction};
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm::sea_query::{Expr, ExprTrait as _};
use sea_orm::{
    ColumnTrait as _, Condition, ConnectOptions, Database, DatabaseConnection, EntityTrait as _,
    QueryFilter as _, QueryOrder as _,
};

mod item {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "key_ordered_items")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub value: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

use item::{Column, Entity};

fn suite() -> TestContainerSuite {
    TestContainerSuite::new("asterforge-db-key-ordered")
}

/// One database: `observer` reads the lock views and the rows; holders and writers get pools of
/// exactly one connection from [`Self::one`].
struct Fixture {
    observer: DatabaseConnection,
    url: String,
}

impl Fixture {
    async fn new(observer: DatabaseConnection, url: String) -> Self {
        observer
            .execute_sql(
                "CREATE TABLE key_ordered_items (id BIGINT PRIMARY KEY, value BIGINT NOT NULL)",
            )
            .await
            .expect("table");
        Self { observer, url }
    }

    /// Replaces the rows with `ids`, each with value 0.
    async fn rows(&self, ids: &[i64]) {
        self.observer
            .execute_sql("DELETE FROM key_ordered_items")
            .await
            .expect("clear");
        let values: Vec<String> = ids.iter().map(|id| format!("({id}, 0)")).collect();
        self.observer
            .execute_sql(&format!(
                "INSERT INTO key_ordered_items (id, value) VALUES {}",
                values.join(", ")
            ))
            .await
            .expect("rows");
    }

    async fn one(&self) -> DatabaseConnection {
        let mut options = ConnectOptions::new(&self.url);
        options.max_connections(1).min_connections(1);
        Database::connect(options).await.expect("one connection")
    }

    /// A pool of one connection and its session.
    async fn session(&self) -> (DatabaseConnection, Session) {
        let db = self.one().await;
        let session = Session::of(&db)
            .await
            .expect("session")
            .expect("a pool of one connection");
        (db, session)
    }

    /// The rows left, as `(id, value)`.
    async fn left(&self) -> Vec<(i64, i64)> {
        Entity::find()
            .order_by_asc(Column::Id)
            .all(&self.observer)
            .await
            .expect("rows")
            .into_iter()
            .map(|row| (row.id, row.value))
            .collect()
    }
}

/// Locks row `id` in a transaction of its own and keeps it until the transaction ends.
async fn hold(db: &DatabaseConnection, id: i64) -> sea_orm::DatabaseTransaction {
    let holder = transaction::begin_write(db).await.expect("begin");
    let LockedOne::Found(row) = Entity::find_by_id(id)
        .one_for_update(&holder)
        .await
        .expect("lock")
    else {
        panic!("row {id} exists");
    };
    drop(row);
    holder
}

/// Two writers select rows 1 and 2, one in ascending and one in descending order, while a holder
/// has row 1. Both lock row 1 first, so both wait there, and neither holds row 2: another
/// transaction locks it without waiting. Once the holder is gone they finish one after the
/// other, without a deadlock.
async fn opposite_orders_queue(fixture: &Fixture) {
    fixture.rows(&[1, 2]).await;
    let holder_db = fixture.one().await;
    let holder = hold(&holder_db, 1).await;

    let (descending, descending_session) = fixture.session().await;
    let (ascending, ascending_session) = fixture.session().await;
    let mut deleting = tokio::spawn(async move {
        with_transaction(&descending, async |txn| {
            KeyOrdered::rows(Entity::find().order_by_desc(Column::Id))
                .delete(txn)
                .await
                .map_err(DbError::from)
        })
        .await
    });
    let mut updating = tokio::spawn(async move {
        with_transaction(&ascending, async |txn| {
            KeyOrdered::rows(Entity::find().order_by_asc(Column::Id))
                .update(txn, |update| {
                    update.col_expr(Column::Value, Expr::col(Column::Value).add(1))
                })
                .await
                .map_err(DbError::from)
        })
        .await
    });
    wait_for_lock_waiter(
        &fixture.observer,
        &[descending_session],
        &mut deleting,
        "the descending writer waits for row 1",
    )
    .await;
    wait_for_lock_waiter(
        &fixture.observer,
        &[ascending_session],
        &mut updating,
        "the ascending writer waits for row 1",
    )
    .await;

    // Neither writer holds row 2 while it waits for row 1.
    let other = fixture.one().await;
    short_lock_waits(&other).await.expect("short lock waits");
    with_transaction(&other, async |txn| {
        let locked = Entity::find_by_id(2).one_for_update(txn).await?;
        assert!(matches!(locked, LockedOne::Found(_)), "row 2 is free");
        Ok::<_, DbError>(())
    })
    .await
    .expect("row 2 is not held by a waiting writer");

    transaction::rollback(holder).await.expect("release row 1");
    let deleted = deleting.await.expect("task").expect("no deadlock");
    let updated = updating.await.expect("task").expect("no deadlock");
    assert_eq!(
        deleted, 2,
        "whichever ran first, the delete removed both rows"
    );
    assert!(
        updated == 0 || updated == 2,
        "the update ran before the delete or after it: {updated}"
    );
    assert_eq!(fixture.left().await, []);
    other.close().await.expect("close");
    holder_db.close().await.expect("close");
}

/// A `SKIP LOCKED` writer passes the row a holder has, without waiting (its lock waits are short,
/// so a wait would fail it), and a free row that fails the recheck, and writes the others.
async fn skip_locked_passes_a_held_row(fixture: &Fixture) {
    fixture.rows(&[1, 2, 3, 4]).await;
    fixture
        .observer
        .execute_sql("UPDATE key_ordered_items SET value = 5 WHERE id = 4")
        .await
        .expect("row 4 no longer matches");
    let holder_db = fixture.one().await;
    let holder = hold(&holder_db, 2).await;

    let writer = fixture.one().await;
    short_lock_waits(&writer).await.expect("short lock waits");
    let deleted = with_transaction(&writer, async |txn| {
        KeyOrdered::rows(Entity::find())
            .skip_locked()
            .recheck(Condition::all().add(Column::Value.eq(0)))
            .delete(txn)
            .await
            .map_err(DbError::from)
    })
    .await
    .expect("a held row is skipped, not waited for");
    assert_eq!(deleted, 2, "rows 1 and 3");
    transaction::rollback(holder).await.expect("release");
    assert_eq!(fixture.left().await, [(2, 0), (4, 5)]);

    // Without `skip_locked` the same writer waits, and its short wait fails it.
    let holder = hold(&holder_db, 2).await;
    let error = with_transaction(&writer, async |txn| {
        KeyOrdered::rows(Entity::find())
            .delete(txn)
            .await
            .map_err(DbError::from)
    })
    .await
    .expect_err("a waiting writer times out");
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout),
        "{error}"
    );
    transaction::rollback(holder).await.expect("release");
    writer.close().await.expect("close");
    holder_db.close().await.expect("close");
}

/// The recheck is decided under the row's lock: a writer waits for a holder that changes row 1,
/// and leaves it once the change no longer matches.
async fn the_recheck_sees_the_holders_change(fixture: &Fixture) {
    fixture.rows(&[1, 2]).await;
    let holder_db = fixture.one().await;
    let holder = hold(&holder_db, 1).await;

    let (writer, session) = fixture.session().await;
    let mut deleting = tokio::spawn(async move {
        with_transaction(&writer, async |txn| {
            KeyOrdered::rows(Entity::find())
                .recheck(Condition::all().add(Column::Value.eq(0)))
                .delete(txn)
                .await
                .map_err(DbError::from)
        })
        .await
    });
    wait_for_lock_waiter(
        &fixture.observer,
        &[session],
        &mut deleting,
        "the writer waits for row 1",
    )
    .await;
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: the holder changes the one row it locked"
    )]
    Entity::update_many()
        .col_expr(Column::Value, Expr::value(5))
        .filter(Column::Id.eq(1))
        .exec(&holder)
        .await
        .expect("the holder changes row 1");
    transaction::commit(holder).await.expect("commit");
    let deleted = deleting.await.expect("task").expect("delete");
    assert_eq!(deleted, 1, "row 2 only");
    assert_eq!(fixture.left().await, [(1, 5)]);
    holder_db.close().await.expect("close");
}

/// A plain read first, then a wait for another writer's lock, then the key read (#799): the
/// writer locked row 1, inserted row 3 and committed while this transaction waited, and the
/// `KeyOrdered` delete of the rows with value 7 finds and deletes row 3. At `REPEATABLE READ`,
/// `MySQL`'s snapshot would date from the plain read and the key read would miss the row; Forge's
/// write transactions are `READ COMMITTED` on both servers.
async fn a_read_before_a_wait_misses_no_committed_row(fixture: &Fixture) {
    fixture.rows(&[1, 2]).await;
    let holder_db = fixture.one().await;
    let holder = hold(&holder_db, 1).await;
    holder
        .execute_sql("INSERT INTO key_ordered_items (id, value) VALUES (3, 7)")
        .await
        .expect("the writer's new row");

    let (writer, session) = fixture.session().await;
    let mut deleting = tokio::spawn(async move {
        with_transaction(&writer, async |txn| {
            txn.execute_sql("SELECT COUNT(*) FROM key_ordered_items")
                .await
                .map_err(DbError::from)?;
            let LockedOne::Found(row) = Entity::find_by_id(1).one_for_update(txn).await? else {
                panic!("row 1 exists");
            };
            drop(row);
            KeyOrdered::rows(Entity::find().filter(Column::Value.eq(7)))
                .delete(txn)
                .await
                .map_err(DbError::from)
        })
        .await
    });
    wait_for_lock_waiter(
        &fixture.observer,
        &[session],
        &mut deleting,
        "the writer waits for row 1, after its plain read",
    )
    .await;
    transaction::commit(holder)
        .await
        .expect("commit the new row");
    let deleted = deleting.await.expect("task").expect("delete");
    assert_eq!(deleted, 1, "the row committed while it waited");
    assert_eq!(fixture.left().await, [(1, 0), (2, 0)]);
    holder_db.close().await.expect("close");
}

async fn run(fixture: &Fixture) {
    opposite_orders_queue(fixture).await;
    skip_locked_passes_a_held_row(fixture).await;
    the_recheck_sees_the_holders_change(fixture).await;
    a_read_before_a_wait_misses_no_committed_row(fixture).await;
}

#[tokio::test]
async fn postgres_key_ordered() {
    let container = PostgresTestContainer::start(&suite()).await;
    let database = container.create_database("key_ordered").await;
    let fixture = Fixture::new(database.connect().await, database.url().to_owned()).await;
    run(&fixture).await;
    fixture.observer.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn mysql_key_ordered() {
    let container = MysqlTestContainer::start(&suite()).await;
    let database = container
        .create_database(&format!("key_ordered_{}", uuid::Uuid::new_v4().simple()))
        .await;
    let fixture = Fixture::new(database.connect().await, database.url().to_owned()).await;
    run(&fixture).await;
    fixture.observer.close().await.expect("close");
    database.cleanup().await;
}
