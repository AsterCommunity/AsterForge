//! Backend-independent exclusive row locking for reads inside write transactions.
//!
//! A write that depends on a row it read must lock that row in the same
//! transaction, otherwise a concurrent writer can change it between the read
//! and the write. `PostgreSQL` and `MySQL` take a row lock with
//! `SELECT ... FOR UPDATE`. `SQLite` has no row locks (`FOR UPDATE` is a syntax
//! error). Forge's `SQLite` writer pool holds a single connection, so write
//! transactions that go through that pool are serialized against each other.
//! The guarantee is per pool: a second writer pool or process on the same
//! file is not serialized by it and instead fails with `SQLITE_BUSY` when it
//! writes after reading a stale snapshot. Open one writer pool per database
//! file.
//!
//! [`LockingSelect`] chooses the right form from the connection's backend, so
//! repository code expresses the intent once instead of matching on the
//! backend at every call site.
//!
//! Call these methods only on a write transaction. On `SQLite` they lock
//! nothing by themselves; the serialization comes from the writer
//! transaction, so a locked read on a read-only handle protects nothing.

use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, EntityTrait, QuerySelect, Select};
use std::future::Future;

/// Exclusive row locking that adapts to the connection's backend.
///
/// See the [module documentation](self) for the `SQLite` semantics.
pub trait LockingSelect<E: EntityTrait>: Sized {
    /// Applies `FOR UPDATE` when the backend supports row locks and leaves
    /// the query unchanged on `SQLite`.
    #[must_use]
    fn for_update_on(self, backend: DatabaseBackend) -> Self;

    /// Loads at most one row and locks it for the rest of the transaction.
    ///
    /// # Errors
    ///
    /// Returns the driver error when the query fails, including a lock-wait
    /// timeout or deadlock, which [`crate::database_error_kind`] classifies.
    fn one_for_update<C: ConnectionTrait>(
        self,
        db: &C,
    ) -> impl Future<Output = Result<Option<E::Model>, DbErr>> + Send;

    /// Loads all matching rows and locks them for the rest of the transaction.
    ///
    /// # Errors
    ///
    /// Returns the driver error when the query fails, including a lock-wait
    /// timeout or deadlock, which [`crate::database_error_kind`] classifies.
    fn all_for_update<C: ConnectionTrait>(
        self,
        db: &C,
    ) -> impl Future<Output = Result<Vec<E::Model>, DbErr>> + Send;
}

impl<E: EntityTrait> LockingSelect<E> for Select<E> {
    fn for_update_on(self, backend: DatabaseBackend) -> Self {
        if supports_row_locks(backend) {
            #[expect(
                clippy::disallowed_methods,
                reason = "the backend-aware locking primitive itself"
            )]
            self.lock_exclusive()
        } else {
            self
        }
    }

    fn one_for_update<C: ConnectionTrait>(
        self,
        db: &C,
    ) -> impl Future<Output = Result<Option<E::Model>, DbErr>> + Send {
        self.for_update_on(db.get_database_backend()).one(db)
    }

    fn all_for_update<C: ConnectionTrait>(
        self,
        db: &C,
    ) -> impl Future<Output = Result<Vec<E::Model>, DbErr>> + Send {
        self.for_update_on(db.get_database_backend()).all(db)
    }
}

/// Whether the backend takes row locks with `SELECT ... FOR UPDATE`.
#[must_use]
pub fn supports_row_locks(backend: DatabaseBackend) -> bool {
    matches!(backend, DatabaseBackend::Postgres | DatabaseBackend::MySql)
}

#[cfg(test)]
mod tests {
    use super::{LockingSelect, supports_row_locks};
    use sea_orm::{ConnectionTrait, DatabaseBackend, EntityTrait, QueryTrait};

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
        item::Entity::find_by_id(1)
            .for_update_on(backend)
            .build(backend)
            .to_string()
    }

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

    #[tokio::test]
    async fn sqlite_locked_reads_return_rows_inside_a_write_transaction() {
        let db = crate::Database::connect(&crate::connection::DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        })
        .open()
        .await
        .expect("sqlite memory database should connect")
        .writer()
        .clone();
        db.execute_unprepared(
            "CREATE TABLE lock_items (id INTEGER PRIMARY KEY, value INTEGER NOT NULL);
             INSERT INTO lock_items (id, value) VALUES (1, 10), (2, 20);",
        )
        .await
        .expect("fixture should be created");

        let (one, all) = crate::transaction::with_transaction(&db, async |txn| {
            let one = item::Entity::find_by_id(2).one_for_update(txn).await?;
            let all = item::Entity::find().all_for_update(txn).await?;
            Ok::<_, crate::DbError>((one, all))
        })
        .await
        .expect("locked reads should succeed on SQLite");

        assert_eq!(one.map(|row| row.value), Some(20));
        assert_eq!(all.len(), 2);
    }
}
