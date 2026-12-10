use crate::ExecuteSql as _;
use std::sync::Arc;

use aster_forge_utils::time::ManualClock;
use chrono::DateTime;
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseBackend, DatabaseConnection, EntityTrait, QueryTrait,
};

use super::{LockedOne, LockingSelect, supports_row_locks, touch_one_for_update};
use crate::clock::Clock;

pub(crate) mod item {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "lock_items")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub value: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn sql(backend: DatabaseBackend) -> String {
    super::for_update_on(item::Entity::find_by_id(1), backend)
        .build(backend)
        .to_string()
}

pub(crate) async fn sqlite(schema: &str) -> DatabaseConnection {
    let db = (crate::connection::DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .open()
    .await
    .expect("sqlite memory database should connect")
    .writer()
    .clone();
    db.execute_sql(schema)
        .await
        .expect("fixture should be created");
    db
}

const ITEMS: &str = "CREATE TABLE lock_items (id INTEGER PRIMARY KEY, value INTEGER NOT NULL);
     INSERT INTO lock_items (id, value) VALUES (1, 10), (2, 20);";

#[test]
fn row_locking_backends_select_for_update() {
    for backend in [DatabaseBackend::Postgres, DatabaseBackend::MySql] {
        assert!(supports_row_locks(backend));
        assert!(sql(backend).ends_with("FOR UPDATE"), "{}", sql(backend));
    }
}

#[test]
fn sqlite_query_is_left_unchanged() {
    assert!(!supports_row_locks(DatabaseBackend::Sqlite));
    let locked = sql(DatabaseBackend::Sqlite);
    let plain = item::Entity::find_by_id(1)
        .build(DatabaseBackend::Sqlite)
        .to_string();
    assert_eq!(locked, plain);
    assert!(!locked.contains("FOR UPDATE"));
}

/// `into_option` keeps a found row's witness, which the clock still reads after; `Absent`
/// becomes `None`.
#[test]
fn into_option_keeps_the_witness_and_maps_absent_to_none() {
    let clock = Clock::new(Arc::new(ManualClock::new(
        DateTime::from_timestamp(1_800_000_000, 0).expect("time"),
    )));
    let found = LockedOne::of(Some(item::Model { id: 2, value: 20 }))
        .into_option()
        .expect("a found row");
    let now = clock.now(&found).expect("stored");
    assert_eq!(now.timestamp(), 1_800_000_000);
    assert_eq!(found.into_row(), item::Model { id: 2, value: 20 });

    assert!(LockedOne::<item::Model>::of(None).into_option().is_none());
}

/// A found row is a witness the clock reads after; an absent one is `Absent`; every row of
/// `all_for_update` is one.
#[tokio::test]
async fn sqlite_locked_reads_return_witnesses_inside_a_write_transaction() {
    let db = sqlite(ITEMS).await;
    let clock = Clock::new(Arc::new(ManualClock::new(
        DateTime::from_timestamp(1_800_000_000, 0).expect("time"),
    )));
    let (value, now, absent, all) = crate::transaction::with_transaction(&db, async |txn| {
        let LockedOne::Found(one) = item::Entity::find_by_id(2).one_for_update(txn).await? else {
            panic!("row 2 exists");
        };
        let now = clock.now(&one);
        let absent = matches!(
            item::Entity::find_by_id(3).one_for_update(txn).await?,
            LockedOne::Absent
        );
        let all = item::Entity::find().all_for_update(txn).await?;
        let all: Vec<i64> = all.iter().map(|locked| locked.value).collect();
        Ok::<_, crate::DbError>((one.into_row().value, now, absent, all))
    })
    .await
    .expect("locked reads should succeed on SQLite");

    assert_eq!(value, 20);
    assert_eq!(now.expect("stored").timestamp(), 1_800_000_000);
    assert!(absent);
    assert_eq!(all, [10, 20]);
}

/// The touch-then-read lock finds the row without changing it, and reports a key nobody holds
/// as `Absent`.
#[tokio::test]
async fn sqlite_touch_locks_existing_rows_only() {
    let db = sqlite(ITEMS).await;
    let (found, absent) = crate::transaction::with_transaction(&db, async |txn| {
        let found = touch_one_for_update::<item::Entity>(
            txn,
            Condition::all().add(item::Column::Id.eq(1)),
            item::Column::Value,
        )
        .await?;
        let absent = touch_one_for_update::<item::Entity>(
            txn,
            Condition::all().add(item::Column::Id.eq(9)),
            item::Column::Value,
        )
        .await?;
        Ok::<_, crate::DbError>((
            match found {
                LockedOne::Found(row) => Some(row.into_row()),
                LockedOne::Absent => None,
            },
            matches!(absent, LockedOne::Absent),
        ))
    })
    .await
    .expect("touch");
    assert_eq!(found, Some(item::Model { id: 1, value: 10 }));
    assert!(absent);
}

/// In a transaction that began `DEFERRED`, the touch takes `SQLite`'s writer lock: a second
/// writer on another pool fails at its `BEGIN IMMEDIATE` until the first ends. A plain read
/// there would lock nothing.
#[tokio::test]
async fn sqlite_touch_takes_the_writer_lock_in_a_deferred_transaction() {
    let directory = aster_forge_test::temp::TestTempDir::new("lock-touch");
    let url = aster_forge_test::temp::sqlite_database_url(directory.join("touch.db"));
    let impatient = |url: String| async move {
        let mut options = sea_orm::ConnectOptions::new(url);
        options.max_connections(1);
        let db = sea_orm::Database::connect(options).await.expect("sqlite");
        crate::testing::lock_wait::short_lock_waits(&db)
            .await
            .expect("short lock waits");
        db
    };
    let first = impatient(url.clone()).await;
    let second = impatient(url).await;
    first.execute_sql(ITEMS).await.expect("fixture");

    #[expect(
        clippy::disallowed_methods,
        reason = "a DEFERRED transaction is the case under test"
    )]
    let deferred = sea_orm::TransactionTrait::begin(&first)
        .await
        .expect("begin");
    let read = item::Entity::find_by_id(1)
        .one_for_update(&deferred)
        .await
        .expect("plain read");
    assert!(matches!(read, LockedOne::Found(_)));
    drop(read);
    let unlocked = crate::transaction::begin_write(&second).await;
    let txn = unlocked.expect("a DEFERRED read holds no writer lock");
    crate::transaction::rollback(txn).await.expect("rollback");

    let LockedOne::Found(row) = touch_one_for_update::<item::Entity>(
        &deferred,
        Condition::all().add(item::Column::Id.eq(1)),
        item::Column::Value,
    )
    .await
    .expect("touch") else {
        panic!("row 1 exists");
    };
    let error = crate::transaction::begin_write(&second)
        .await
        .expect_err("the touch holds the writer lock");
    assert_eq!(
        error.database_error_kind(),
        Some(crate::DatabaseErrorKind::LockTimeout),
        "{error}"
    );
    drop(row);
    crate::transaction::rollback(deferred)
        .await
        .expect("rollback");
    crate::transaction::begin_write(&second)
        .await
        .expect("free after the first ended");
    first.close().await.expect("close");
    second.close().await.expect("close");
}

/// Each lock clause by backend (#622): `FOR UPDATE`, `FOR UPDATE SKIP LOCKED` and a shared lock
/// where the backend takes row locks, the query unchanged on `SQLite`.
#[test]
fn lock_clauses_by_backend() {
    use super::{Clause, lock_clause};

    let render = |backend, clause| {
        lock_clause(item::Entity::find_by_id(1), backend, clause)
            .build(backend)
            .to_string()
    };
    for backend in [DatabaseBackend::Postgres, DatabaseBackend::MySql] {
        assert!(render(backend, Clause::Exclusive).ends_with("FOR UPDATE"));
        assert!(render(backend, Clause::SkipLocked).ends_with("FOR UPDATE SKIP LOCKED"));
        let shared = render(backend, Clause::Shared);
        assert!(
            shared.contains("SHARE") && !shared.contains("UPDATE"),
            "{shared}"
        );
    }
    let plain = item::Entity::find_by_id(1)
        .build(DatabaseBackend::Sqlite)
        .to_string();
    for clause in [Clause::Exclusive, Clause::SkipLocked, Clause::Shared] {
        assert_eq!(render(DatabaseBackend::Sqlite, clause), plain);
    }
}

/// On `SQLite` every form is a plain read under the writer lock of the transaction: the rows are
/// all found (nothing else holds one), and the shared witness is one the clock reads after.
#[tokio::test]
async fn sqlite_forms_are_plain_reads_in_a_transaction() {
    let db = sqlite(ITEMS).await;
    let clock = Clock::new(Arc::new(ManualClock::new(
        DateTime::from_timestamp(1_800_000_000, 0).expect("time"),
    )));
    crate::transaction::with_transaction(&db, async |txn| {
        let LockedOne::Found(one) = item::Entity::find_by_id(1)
            .one_for_update_skip_locked(txn)
            .await?
        else {
            panic!("row 1");
        };
        assert_eq!(one.value, 10);
        let all = item::Entity::find().all_for_update_skip_locked(txn).await?;
        assert_eq!(all.len(), 2);
        let shared = item::Entity::find_by_id(2)
            .one_for_share(txn)
            .await?
            .expect("row 2");
        assert_eq!(
            clock.now(&shared).expect("stored").timestamp(),
            1_800_000_000
        );
        assert_eq!(shared.into_row().value, 20);
        let shared = item::Entity::find().all_for_share(txn).await?;
        assert_eq!(shared.len(), 2);
        assert!(
            item::Entity::find_by_id(3)
                .one_for_share(txn)
                .await?
                .is_none()
        );
        Ok::<_, crate::DbError>(())
    })
    .await
    .expect("transaction");
}
