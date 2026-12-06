//! The lock witnesses against real backends (#286): `insert_locked` reports a taken key as
//! `None` without ending the transaction, on a table with a given key and one with a generated
//! key (the `MySQL` affected-rows trap), and every witness is a lock another transaction waits
//! for. `SQLite` always; `PostgreSQL` and `MySQL` with `database-container-tests`.

// The SQLite case needs `sqlite`, the container cases `database-container-tests` (#293).
#![cfg(any(feature = "sqlite", feature = "database-container-tests"))]

use aster_forge_db::DbError;
use aster_forge_db::lock::{ensure_locked, insert_locked};
use aster_forge_db::transaction::with_transaction;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, NotSet, Set};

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
        db.execute_unprepared(&sql).await.expect("table");
    }
}

/// A taken primary or secondary key is `None`, writes nothing, and the transaction goes on and
/// commits what it wrote after it.
async fn taken_keys_write_nothing_and_keep_the_transaction(db: &DatabaseConnection) {
    with_transaction(db, async |txn| {
        let keyed = insert_locked(txn, keyed_row("a", "alias-a")).await?;
        assert_eq!(keyed.as_ref().map(|row| row.key().as_str()), Some("a"));
        let counted = insert_locked(txn, counted_row("one")).await?;
        assert!(counted.as_ref().is_some_and(|row| *row.key() > 0));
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
        drop(ensure_locked(txn, keyed_row("other", "shared"), [keyed::Column::Key]).await?);
        Ok::<_, DbError>(())
    })
    .await;
    assert!(
        refused.is_err(),
        "a placeholder taking another row's unique key is refused"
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
    use aster_forge_db::lock::{LockedOne, LockingSelect as _, ensure_locked, insert_locked};
    use aster_forge_db::transaction::{self, with_transaction};
    use aster_forge_db::{DatabaseErrorKind, DbError};
    use aster_forge_test::mysql::MysqlTestContainer;
    use aster_forge_test::postgres::PostgresTestContainer;
    use aster_forge_test::suite::TestContainerSuite;
    use sea_orm::{
        ColumnTrait as _, ConnectionTrait as _, DatabaseConnection, EntityTrait as _,
        QueryFilter as _,
    };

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
                    txn.execute_unprepared(set_local)
                        .await
                        .map_err(DbError::from)?;
                }
                match op {
                    "insert" => drop(insert_locked(txn, super::keyed_row("held", "held")).await?),
                    "ensure" => drop(
                        ensure_locked(txn, super::keyed_row("x", "x"), [super::keyed::Column::Key])
                            .await?,
                    ),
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

        let holder = transaction::begin(db).await.expect("begin");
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
        let holder = transaction::begin(db).await.expect("begin");
        let ensured = ensure_locked(
            &holder,
            super::keyed_row("x", "other"),
            [super::keyed::Column::Key],
        )
        .await
        .expect("ensure an existing row");
        contend("ensure").await;
        contend("lock").await;
        drop(ensured);
        transaction::rollback(holder).await.expect("rollback");

        let holder = transaction::begin(db).await.expect("begin");
        let LockedOne::Found(found) = super::keyed::Entity::find()
            .filter(super::keyed::Column::Key.eq("x"))
            .one_for_update(&holder)
            .await
            .expect("lock")
        else {
            panic!("row x exists");
        };
        assert_eq!(found.row().alias, "x", "ensure kept the existing row");
        contend("ensure").await;
        contend("lock").await;
        drop(found);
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
        contender.close().await.expect("close");
        db.close().await.expect("close");
        database.cleanup().await;
    }

    #[tokio::test]
    async fn mysql_witnesses() {
        let container = MysqlTestContainer::start(&suite()).await;
        let name = format!("lock_witness_{}", uuid::Uuid::new_v4().simple());
        container.remember_resource(&name);
        let root = sea_orm::Database::connect(container.root_url())
            .await
            .expect("mysql root");
        root.execute_unprepared(&format!("CREATE DATABASE `{name}`"))
            .await
            .expect("database");
        let db = sea_orm::Database::connect(container.database_url(&name))
            .await
            .expect("mysql");
        let mut contender = sea_orm::ConnectOptions::new(container.database_url(&name));
        contender.max_connections(1);
        let contender = sea_orm::Database::connect(contender).await.expect("mysql");
        aster_forge_db::lock_wait::short_lock_waits(&contender)
            .await
            .expect("short lock waits");
        super::create_tables(&db).await;
        super::taken_keys_write_nothing_and_keep_the_transaction(&db).await;
        super::an_ensure_never_rewrites_another_row(&db).await;
        witnesses_are_locks(&db, &contender, None).await;
        contender.close().await.expect("close");
        db.close().await.expect("close");
        root.execute_unprepared(&format!("DROP DATABASE `{name}`"))
            .await
            .expect("drop");
        root.close().await.expect("close");
        container.forget_resource(&name);
    }
}
