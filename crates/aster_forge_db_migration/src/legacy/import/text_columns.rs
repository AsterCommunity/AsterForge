//! [`TextColumns`]: which target columns compare under an explicit collation on `PostgreSQL`.

use std::collections::BTreeSet;

use sea_orm_migration::prelude::DbErr;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, Value};

/// The target's columns of a collatable type on `PostgreSQL` (empty elsewhere), compared under an
/// explicit collation by `equal_to`.
pub(super) struct TextColumns(BTreeSet<String>);

impl TextColumns {
    /// The columns named `columns`.
    pub(super) const fn new(columns: BTreeSet<String>) -> Self {
        Self(columns)
    }

    /// The collatable columns of `table` on `PostgreSQL`; none on the other backends.
    pub(super) async fn of<C: ConnectionTrait>(
        db: &C,
        backend: DatabaseBackend,
        table: &str,
    ) -> Result<Self, DbErr> {
        if backend != DatabaseBackend::Postgres {
            return Ok(Self::new(BTreeSet::new()));
        }
        let sql = "SELECT attname::text FROM pg_attribute \
                   WHERE attrelid = to_regclass(quote_ident($1)) AND attnum > 0 \
                   AND NOT attisdropped AND attcollation <> 0";
        let values: Vec<Value> = vec![table.into()];
        db.query_all_raw(crate::forge::statement(backend, sql, values))
            .await?
            .iter()
            .map(|row| row.try_get_by_index::<String>(0))
            .collect::<Result<_, _>>()
            .map(Self::new)
    }

    /// Whether `column` is one of them (`PostgreSQL` resolves quoted names exactly).
    pub(super) fn contains(&self, column: &str) -> bool {
        self.0.contains(column)
    }
}
