//! The statements of [`super::NameKeyTable`]: the rows read page by page, the id check, the
//! names of the rows in a group and the batched key update. The configured names are plain
//! identifiers (`is_plain_identifier`), so quoting them is enough.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use aster_forge_db::bind_limit::items_per_statement;
use sea_orm_migration::prelude::{Alias, Expr, ExprTrait as _, LockType, Order, Query};
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, QueryResult, Statement, Value};

use aster_forge_db::transaction::InTransaction;

use super::plan::{KeyWrite, StoredKeys, StoredRow, TablePlan};
use super::{NameKeyColumnsError, NameKeyTable};

/// Rows read per statement: bounds what one page holds in memory, names included.
const PAGE_ROWS: u64 = 10_000;

/// Which pass reads a table's rows: the check reads them plainly on any connection; the fill
/// reads the stored keys too and, on `MySQL`, locks what it reads (`PostgreSQL`'s fill holds a
/// table lock instead). Private to this module, and only the `_for_fill` entries build
/// [`Pass::Fill`]: each takes the fill's transaction (`&impl InTransaction`) and passes it as the
/// connection along with the pass. The shared readers stay generic over `ConnectionTrait` for the
/// check, so the type alone does not tie `Fill` to a transaction; this module does.
#[derive(Clone, Copy)]
enum Pass {
    Check,
    Fill,
}

impl Pass {
    const fn stored_keys(self) -> StoredKeys {
        match self {
            Self::Check => StoredKeys::Skipped,
            Self::Fill => StoredKeys::Read,
        }
    }

    fn lock(self, backend: DatabaseBackend) -> bool {
        matches!(self, Self::Fill) && backend == DatabaseBackend::MySql
    }
}

impl NameKeyTable {
    /// The check's plan: every row folded into a [`TablePlan`], read in pages ordered by id,
    /// without the stored keys and without locks.
    pub(super) async fn plan<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<TablePlan, NameKeyColumnsError> {
        self.fold_pages(db, backend, Pass::Check).await
    }

    /// The fill's plan, in its transaction: the stored keys too (the plan collects the writes),
    /// and on `MySQL` every page `FOR UPDATE`.
    pub(super) async fn plan_for_fill(
        &self,
        txn: &impl InTransaction,
        backend: DatabaseBackend,
    ) -> Result<TablePlan, NameKeyColumnsError> {
        self.fold_pages(txn, backend, Pass::Fill).await
    }

    async fn fold_pages<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        pass: Pass,
    ) -> Result<TablePlan, NameKeyColumnsError> {
        let (stored_keys, lock) = (pass.stored_keys(), pass.lock(backend));
        if let Some(id) = self.duplicate_id(db, backend).await? {
            return Err(NameKeyColumnsError::IdNotUnique {
                table: self.table,
                id,
            });
        }
        let mut plan = TablePlan::new(self.scope.len(), stored_keys);
        let mut after = None;
        loop {
            let mut select = Query::select();
            select
                .expr(integer(backend, Expr::col(Alias::new(self.id))))
                .column(Alias::new(self.name));
            for expression in &self.scope {
                select.expr(integer(backend, expression.clone()));
            }
            if stored_keys == StoredKeys::Read {
                select.column(Alias::new(self.key));
            }
            select.from(Alias::new(self.table));
            if let Some(after) = after {
                select.and_where(Expr::col(Alias::new(self.id)).gt(after));
            }
            select
                .order_by(Alias::new(self.id), Order::Asc)
                .limit(PAGE_ROWS);
            if lock {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a raw statement on a product table named at run time: no entity, so no Model to witness the lock (#622); Pass::Fill is private to this module and built only by plan_for_fill, which passes its &impl InTransaction (the fill's transaction) as db, so the lock is taken there (on MySQL; PostgreSQL holds LOCK TABLE instead); it locks each table's rows in ascending id pages, the tables in the set's order, the same order on every run"
                )]
                select.lock(LockType::Update);
            }
            let rows = db.query_all_raw(backend.build(&select)).await?;
            for row in &rows {
                let row = self.stored_row(row, stored_keys)?;
                plan.add(&row);
                after = Some(row.id);
            }
            if u64::try_from(rows.len()).map_or(true, |read| read < PAGE_ROWS) {
                return Ok(plan);
            }
        }
    }

    fn stored_row(
        &self,
        row: &QueryResult,
        stored_keys: StoredKeys,
    ) -> Result<StoredRow, NameKeyColumnsError> {
        let scope_end = self.scope.len().saturating_add(2);
        Ok(StoredRow {
            id: row.try_get_by_index::<i64>(0)?,
            name: row.try_get_by_index::<Option<String>>(1)?,
            scope: (2..scope_end)
                .map(|index| row.try_get_by_index::<Option<i64>>(index))
                .collect::<Result<_, _>>()?,
            key: if stored_keys == StoredKeys::Read {
                row.try_get_by_index::<Option<Vec<u8>>>(scope_end)?
            } else {
                None
            },
        })
    }

    /// An id that more than one row holds, if any: the id column must identify one row, or the
    /// pages and the writes by id would go wrong.
    async fn duplicate_id<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<Option<i64>, NameKeyColumnsError> {
        let id = quote(backend, self.id);
        #[expect(
            clippy::wildcard_enum_match_arm,
            reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
        )]
        let cast = match backend {
            DatabaseBackend::Postgres => format!("CAST({id} AS BIGINT)"),
            DatabaseBackend::MySql => format!("CAST({id} AS SIGNED)"),
            _ => id.clone(),
        };
        let sql = format!(
            "SELECT {cast} FROM {table} GROUP BY {id} HAVING COUNT(*) > 1 ORDER BY {id} LIMIT 1",
            table = quote(backend, self.table),
        );
        Ok(db
            .query_one_raw(Statement::from_string(backend, sql))
            .await?
            .map(|row| row.try_get_by_index::<i64>(0))
            .transpose()?)
    }

    /// The check's read of the stored names of the rows `ids`, without locks.
    pub(super) async fn names<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        ids: &[i64],
    ) -> Result<BTreeMap<i64, String>, NameKeyColumnsError> {
        self.read_names(db, backend, ids, Pass::Check).await
    }

    /// The fill's read of the stored names of the rows `ids`, in its transaction: on `MySQL`
    /// `FOR UPDATE`, which holds off updates and deletes of these rows until the fill commits
    /// (`PostgreSQL`'s `LOCK TABLE` already holds every writer off).
    pub(super) async fn names_for_fill(
        &self,
        txn: &impl InTransaction,
        backend: DatabaseBackend,
        ids: &[i64],
    ) -> Result<BTreeMap<i64, String>, NameKeyColumnsError> {
        self.read_names(txn, backend, ids, Pass::Fill).await
    }

    /// The stored names of the rows `ids`, in statements of the backend's bind limit.
    async fn read_names<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        ids: &[i64],
        pass: Pass,
    ) -> Result<BTreeMap<i64, String>, NameKeyColumnsError> {
        let lock = pass.lock(backend);
        let mut names = BTreeMap::new();
        for chunk in ids.chunks(items_per_statement(backend, NonZeroUsize::MIN).get()) {
            let mut select = Query::select();
            select
                .expr(integer(backend, Expr::col(Alias::new(self.id))))
                .column(Alias::new(self.name))
                .from(Alias::new(self.table))
                .and_where(Expr::col(Alias::new(self.id)).is_in(chunk.iter().copied()));
            if lock {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a raw statement on a product table named at run time: no entity, so no Model to witness the lock (#622); Pass::Fill is private to this module and built only by names_for_fill, which passes its &impl InTransaction (the fill's transaction) as db; it runs after plan_for_fill locked these rows in ascending id pages, so it takes no lock the plan does not already hold"
                )]
                select.lock(LockType::Update);
            }
            for row in db.query_all_raw(backend.build(&select)).await? {
                names.insert(
                    row.try_get_by_index::<i64>(0)?,
                    row.try_get_by_index::<Option<String>>(1)?
                        .unwrap_or_default(),
                );
            }
        }
        Ok(names)
    }

    /// Writes `writes` in statements of as many rows as the backend's bind limit allows, each
    /// an update joined with a list of `(id, key)` rows, so a statement costs one lookup by id
    /// per row (a `CASE` over the ids would cost one comparison per listed id per row).
    pub(super) async fn write<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        writes: &[KeyWrite],
    ) -> Result<(), NameKeyColumnsError> {
        // Two values per row: the id and the key.
        let per_statement = items_per_statement(backend, NonZeroUsize::MIN.saturating_add(1));
        for chunk in writes.chunks(per_statement.get()) {
            let mut values = Vec::with_capacity(chunk.len().saturating_mul(2));
            for write in chunk {
                values.push(Value::from(write.id));
                values.push(write.key.map_or(Value::Bytes(None), Value::from));
            }
            db.execute_raw(Statement::from_sql_and_values(
                backend,
                self.update_sql(backend, chunk.len()),
                values,
            ))
            .await?;
        }
        Ok(())
    }

    /// The update of [`Self::write`] for `rows` rows.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
    )]
    fn update_sql(&self, backend: DatabaseBackend, rows: usize) -> String {
        let (table, id, key) = (self.table, self.id, self.key);
        match backend {
            DatabaseBackend::Postgres => {
                // Two parameters per row; `rows` fits a statement's bind limit, so this never
                // saturates.
                let list = (1..=rows.saturating_mul(2))
                    .step_by(2)
                    .map(|id| format!("(${id}::bigint, ${}::bytea)", id.saturating_add(1)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "UPDATE \"{table}\" SET \"{key}\" = v.k FROM (VALUES {list}) AS v (id, k) \
                     WHERE \"{table}\".\"{id}\" = v.id"
                )
            }
            // Row constructors in a derived table: MySQL 8.0.19 and later.
            DatabaseBackend::MySql => {
                let list = vec!["ROW(?, ?)"; rows].join(", ");
                format!(
                    "UPDATE `{table}` JOIN (VALUES {list}) AS v ON `{table}`.`{id}` = v.column_0 \
                     SET `{table}`.`{key}` = v.column_1"
                )
            }
            // UPDATE ... FROM: SQLite 3.33 and later.
            _ => {
                let list = vec!["(?, ?)"; rows].join(", ");
                format!(
                    "UPDATE \"{table}\" SET \"{key}\" = v.column2 FROM (VALUES {list}) AS v \
                     WHERE \"{table}\".\"{id}\" = v.column1"
                )
            }
        }
    }
}

/// `expression` as a 64-bit integer on every backend, so any integer column or expression reads
/// back as `i64` (sqlx's `PostgreSQL` decoding is exact).
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
fn integer(backend: DatabaseBackend, expression: Expr) -> Expr {
    let target = match backend {
        DatabaseBackend::Postgres => "BIGINT",
        DatabaseBackend::MySql => "SIGNED",
        _ => "INTEGER",
    };
    expression.cast_as(Alias::new(target))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
fn quote(backend: DatabaseBackend, identifier: &str) -> String {
    match backend {
        DatabaseBackend::MySql => format!("`{identifier}`"),
        _ => format!("\"{identifier}\""),
    }
}
