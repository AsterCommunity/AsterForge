//! The lock witnesses against real backends (#286): `insert_locked` reports a taken key as
//! `None` without ending the transaction, on a table with a given key and one with a generated
//! key (the `MySQL` affected-rows trap), and every witness is a lock another transaction waits
//! for. `SQLite` always; `PostgreSQL` and `MySQL` with `database-container-tests`.

// The SQLite case needs `sqlite`, the container cases `database-container-tests` (#293).
#![cfg(any(feature = "sqlite", feature = "database-container-tests"))]
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::lock::{ensure_locked, insert_locked};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use sea_orm::{
    ColumnTrait as _, DatabaseBackend, DatabaseConnection, EntityTrait, NotSet, QueryFilter as _,
    Set,
};

mod keyed {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "witness_keyed")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub key: String,
        #[sea_orm(unique)]
        pub alias: String,
        pub hits: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod counted {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "witness_counted")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        #[sea_orm(unique)]
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn keyed_row(key: &str, alias: &str) -> keyed::ActiveModel {
    keyed::ActiveModel {
        key: Set(key.to_owned()),
        alias: Set(alias.to_owned()),
        hits: Set(0),
    }
}

/// The whole row `ensure_locked` takes as its placeholder.
fn keyed_model(key: &str, alias: &str) -> keyed::Model {
    keyed::Model {
        key: key.to_owned(),
        alias: alias.to_owned(),
        hits: 0,
    }
}

fn counted_row(name: &str) -> counted::ActiveModel {
    counted::ActiveModel {
        id: NotSet,
        name: Set(name.to_owned()),
    }
}

async fn create_tables(db: &DatabaseConnection) {
    let generated = match db.get_database_backend() {
        DatabaseBackend::Postgres => "id BIGSERIAL PRIMARY KEY",
        DatabaseBackend::MySql => "id BIGINT AUTO_INCREMENT PRIMARY KEY",
        _ => "id INTEGER PRIMARY KEY AUTOINCREMENT",
    };
    for sql in [
        "CREATE TABLE witness_keyed (\"key\" VARCHAR(64) PRIMARY KEY, \
         alias VARCHAR(64) NOT NULL UNIQUE, hits BIGINT NOT NULL)"
            .to_owned(),
        format!("CREATE TABLE witness_counted ({generated}, name VARCHAR(64) NOT NULL UNIQUE)"),
    ] {
        let sql = if db.get_database_backend() == DatabaseBackend::MySql {
            sql.replace('"', "`")
        } else {
            sql
        };
        db.execute_sql(&sql).await.expect("table");
    }
}

/// A taken primary or secondary key is `None`, writes nothing, and the transaction goes on and
/// commits what it wrote after it.
async fn taken_keys_write_nothing_and_keep_the_transaction(db: &DatabaseConnection) {
    with_transaction(db, async |txn| {
        let keyed = insert_locked(txn, keyed_row("a", "alias-a")).await?;
        assert_eq!(keyed.as_ref().map(|row| row.key().as_str()), Some("a"));
        let counted = insert_locked(txn, counted_row("one")).await?;
        // The generated key is the inserted row's id, read back on every backend (`RETURNING`
        // on PostgreSQL and SQLite, the last insert id on MySQL), not just any positive number.
        let stored = counted::Entity::find()
            .filter(counted::Column::Name.eq("one"))
            .one(txn)
            .await?
            .expect("the inserted row");
        assert_eq!(counted.as_ref().map(|row| *row.key()), Some(stored.id));
        drop((keyed, counted));
        Ok::<_, DbError>(())
    })
    .await
    .expect("first inserts");
    with_transaction(db, async |txn| {
        assert!(
            insert_locked(txn, keyed_row("a", "alias-b"))
                .await?
                .is_none()
        );
        assert!(
            insert_locked(txn, keyed_row("b", "alias-a"))
                .await?
                .is_none()
        );
        assert!(insert_locked(txn, counted_row("one")).await?.is_none());
        let after = insert_locked(txn, keyed_row("c", "alias-c")).await?;
        assert!(after.is_some(), "the transaction goes on after a taken key");
        drop(after);
        Ok::<_, DbError>(())
    })
    .await
    .expect("a taken key keeps the transaction");
    let keys: Vec<String> = keyed::Entity::find()
        .all(db)
        .await
        .expect("rows")
        .into_iter()
        .map(|row| row.key)
        .collect();
    assert_eq!(keys, ["a", "c"]);
    assert_eq!(
        counted::Entity::find().all(db).await.expect("rows").len(),
        1
    );
}

/// An ensure whose placeholder takes another unique key of an existing row is refused and changes
/// no row, on every backend: `MySQL`'s `ON DUPLICATE KEY` matches any unique key, and an update
/// of the key column there would have moved the other row to the placeholder's key.
async fn an_ensure_never_rewrites_another_row(db: &DatabaseConnection) {
    with_transaction(db, async |txn| {
        drop(insert_locked(txn, keyed_row("owner", "shared")).await?);
        Ok::<_, DbError>(())
    })
    .await
    .expect("the owner row");
    let refused = with_transaction(db, async |txn| {
        drop(ensure_locked(txn, keyed_model("other", "shared")).await?);
        Ok::<_, DbError>(())
    })
    .await;
    // The same refusal on every backend (#611): a unique-key conflict, inferred on MySQL.
    let refused = refused.expect_err("a placeholder taking another row's unique key is refused");
    assert_eq!(
        refused.database_error_kind(),
        Some(DatabaseErrorKind::UniqueConstraint),
        "{refused:?}"
    );
    let rows: Vec<(String, String)> = keyed::Entity::find()
        .all(db)
        .await
        .expect("rows")
        .into_iter()
        .filter(|row| row.alias == "shared")
        .map(|row| (row.key, row.alias))
        .collect();
    assert_eq!(rows, [("owner".to_owned(), "shared".to_owned())]);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_taken_keys_write_nothing() {
    let db = sea_orm::Database::connect("sqlite::memory:")
        .await
        .expect("sqlite");
    create_tables(&db).await;
    taken_keys_write_nothing_and_keep_the_transaction(&db).await;
    an_ensure_never_rewrites_another_row(&db).await;
    db.close().await.expect("close");
}

#[cfg(feature = "database-container-tests")]
mod containers {
    use aster_forge_db::ExecuteSql as _;
    use aster_forge_db::lock::{LockedOne, LockingSelect as _, ensure_locked, insert_locked};
    use aster_forge_db::transaction::{self, with_transaction};
    use aster_forge_db::{DatabaseErrorKind, DbError};
    use aster_forge_test::mysql::MysqlTestContainer;
    use aster_forge_test::postgres::PostgresTestContainer;
    use aster_forge_test::suite::TestContainerSuite;
    use sea_orm::{ColumnTrait as _, DatabaseConnection, EntityTrait as _, QueryFilter as _};

    fn suite() -> TestContainerSuite {
        TestContainerSuite::new("asterforge-db-lock-witness")
    }

    /// What the holder's witness stands for blocks the contender, which fails with a lock timeout
    /// instead of reading or writing through it: an uncommitted insert, an ensured row and a found
    /// row. The contender's waits are short: `set_local` sets it in each of its transactions
    /// (`PostgreSQL`'s `SET LOCAL`), or it is a one-connection pool with `short_lock_waits`.
    async fn witnesses_are_locks(
        db: &DatabaseConnection,
        contender: &DatabaseConnection,
        set_local: Option<&str>,
    ) {
        let contend = async |op: &'static str| {
            let error = with_transaction(contender, async |txn| {
                if let Some(set_local) = set_local {
                    txn.execute_sql(set_local).await.map_err(DbError::from)?;
                }
                match op {
                    "insert" => drop(insert_locked(txn, super::keyed_row("held", "held")).await?),
                    "ensure" => drop(ensure_locked(txn, super::keyed_model("x", "x")).await?),
                    _ => drop(
                        super::keyed::Entity::find()
                            .filter(super::keyed::Column::Key.eq("x"))
                            .one_for_update(txn)
                            .await?,
                    ),
                }
                Ok::<_, DbError>(())
            })
            .await
            .expect_err(op);
            assert_eq!(
                error.database_error_kind(),
                Some(DatabaseErrorKind::LockTimeout),
                "{op}: {error}"
            );
        };

        let holder = transaction::begin_write(db).await.expect("begin");
        let inserted = insert_locked(&holder, super::keyed_row("held", "held"))
            .await
            .expect("insert")
            .expect("fresh");
        contend("insert").await;
        drop(inserted);
        transaction::rollback(holder).await.expect("rollback");

        with_transaction(db, async |txn| {
            drop(insert_locked(txn, super::keyed_row("x", "x")).await?);
            Ok::<_, DbError>(())
        })
        .await
        .expect("row x");
        let holder = transaction::begin_write(db).await.expect("begin");
        let ensured = ensure_locked(&holder, super::keyed_model("x", "other"))
            .await
            .expect("ensure an existing row");
        contend("ensure").await;
        contend("lock").await;
        drop(ensured);
        transaction::rollback(holder).await.expect("rollback");

        let holder = transaction::begin_write(db).await.expect("begin");
        let LockedOne::Found(found) = super::keyed::Entity::find()
            .filter(super::keyed::Column::Key.eq("x"))
            .one_for_update(&holder)
            .await
            .expect("lock")
        else {
            panic!("row x exists");
        };
        assert_eq!(found.alias, "x", "ensure kept the existing row");
        contend("ensure").await;
        contend("lock").await;
        drop(found);
        transaction::rollback(holder).await.expect("rollback");
    }

    /// `SKIP LOCKED` passes over a row another transaction holds, without waiting, and returns the
    /// rest; a shared lock lets another shared reader through and keeps a writer waiting (#622).
    async fn skip_locked_and_shared_locks(
        db: &DatabaseConnection,
        contender: &DatabaseConnection,
        set_local: Option<&str>,
    ) {
        use aster_forge_db::lock::LockingSelect as _;

        for (key, alias) in [("s1", "s1"), ("s2", "s2")] {
            with_transaction(db, async |txn| {
                drop(insert_locked(txn, super::keyed_row(key, alias)).await?);
                Ok::<_, DbError>(())
            })
            .await
            .expect("row");
        }
        let in_set =
            || super::keyed::Entity::find().filter(super::keyed::Column::Key.is_in(["s1", "s2"]));
        let holder = transaction::begin_write(db).await.expect("begin");
        let held = super::keyed::Entity::find()
            .filter(super::keyed::Column::Key.eq("s1"))
            .one_for_update(&holder)
            .await
            .expect("lock s1");
        let (one, all) = with_transaction(contender, async |txn| {
            if let Some(set_local) = set_local {
                txn.execute_sql(set_local).await.map_err(DbError::from)?;
            }
            let one = super::keyed::Entity::find()
                .filter(super::keyed::Column::Key.eq("s1"))
                .one_for_update_skip_locked(txn)
                .await?
                .into_option()
                .is_some();
            let all: Vec<String> = in_set()
                .all_for_update_skip_locked(txn)
                .await?
                .into_iter()
                .map(|row| row.into_row().key)
                .collect();
            Ok::<_, DbError>((one, all))
        })
        .await
        .expect("skip-locked reads do not wait");
        assert!(!one, "the held row is skipped");
        assert_eq!(all, ["s2"], "only the free row is returned");
        drop(held);
        transaction::rollback(holder).await.expect("rollback");

        let holder = transaction::begin_write(db).await.expect("begin");
        let shared = super::keyed::Entity::find()
            .filter(super::keyed::Column::Key.eq("s1"))
            .one_for_share(&holder)
            .await
            .expect("share s1")
            .expect("row s1");
        let reader = with_transaction(contender, async |txn| {
            if let Some(set_local) = set_local {
                txn.execute_sql(set_local).await.map_err(DbError::from)?;
            }
            Ok::<_, DbError>(
                in_set()
                    .all_for_share(txn)
                    .await?
                    .into_iter()
                    .map(|row| row.into_row().key)
                    .collect::<Vec<_>>(),
            )
        })
        .await
        .expect("a second shared reader does not wait");
        assert_eq!(reader.len(), 2);
        let writer = with_transaction(contender, async |txn| {
            if let Some(set_local) = set_local {
                txn.execute_sql(set_local).await.map_err(DbError::from)?;
            }
            drop(
                super::keyed::Entity::find()
                    .filter(super::keyed::Column::Key.eq("s1"))
                    .one_for_update(txn)
                    .await?,
            );
            Ok::<_, DbError>(())
        })
        .await
        .expect_err("a writer waits for the shared lock");
        assert_eq!(
            writer.database_error_kind(),
            Some(DatabaseErrorKind::LockTimeout),
            "{writer}"
        );
        drop(shared);
        transaction::rollback(holder).await.expect("rollback");
    }

    #[tokio::test]
    async fn postgres_witnesses() {
        let container = PostgresTestContainer::start(&suite()).await;
        let database = container.create_database("lock_witness").await;
        let db = database.connect().await;
        let contender = database.connect().await;
        super::create_tables(&db).await;
        super::taken_keys_write_nothing_and_keep_the_transaction(&db).await;
        super::an_ensure_never_rewrites_another_row(&db).await;
        witnesses_are_locks(&db, &contender, Some("SET LOCAL lock_timeout = '200ms'")).await;
        skip_locked_and_shared_locks(&db, &contender, Some("SET LOCAL lock_timeout = '200ms'"))
            .await;
        contender.close().await.expect("close");
        db.close().await.expect("close");
        database.cleanup().await;
    }

    #[tokio::test]
    async fn mysql_witnesses() {
        let container = MysqlTestContainer::start(&suite()).await;
        let database = container
            .create_database(&format!("lock_witness_{}", uuid::Uuid::new_v4().simple()))
            .await;
        let db = database.connect().await;
        let mut contender = sea_orm::ConnectOptions::new(database.url());
        contender.max_connections(1);
        let contender = sea_orm::Database::connect(contender).await.expect("mysql");
        aster_forge_db::testing::lock_wait::short_lock_waits(&contender)
            .await
            .expect("short lock waits");
        super::create_tables(&db).await;
        super::taken_keys_write_nothing_and_keep_the_transaction(&db).await;
        super::an_ensure_never_rewrites_another_row(&db).await;
        witnesses_are_locks(&db, &contender, None).await;
        skip_locked_and_shared_locks(&db, &contender, None).await;
        contender.close().await.expect("close");
        db.close().await.expect("close");
        database.cleanup().await;
    }
}
