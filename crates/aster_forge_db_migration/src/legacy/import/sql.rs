//! The SQL fragments every phase builds: key matches, source rows, counts, comparisons and
//! quoting.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, ExecResult, Value};

use super::LegacyImport;

/// Whether a comparison treats two `NULL`s as equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Nulls {
    /// Two `NULL`s compare equal (`<=>`, `IS NOT DISTINCT FROM`, `IS`).
    Equal,
    /// `NULL` equals nothing (`=`).
    Distinct,
}

/// Which source rows [`LegacyImport::source_rows`] selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceRows {
    /// Every legacy row.
    All,
    /// Only the rows already in the target.
    InTarget,
}

impl LegacyImport {
    /// `t.<key>` equals its source value for every primary key column: `s.<key>`, or the value
    /// derived from `s` for a derived key column (a [`DerivedValue::Column`] key compares with
    /// the legacy column it is copied from).
    pub(super) fn key_match(&self, backend: DatabaseBackend) -> String {
        self.key
            .iter()
            .map(|column| {
                self.derived_match(backend, column, Nulls::Distinct)
                    .unwrap_or_else(|| equal(backend, column, Nulls::Distinct))
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// `FROM <source> s`, optionally only the rows already in the target.
    pub(super) fn source_rows(&self, backend: DatabaseBackend, rows_of: SourceRows) -> String {
        let rows = format!("FROM {} s", quote(backend, &self.legacy_table));
        if rows_of == SourceRows::InTarget {
            format!(
                "{rows} WHERE EXISTS (SELECT 1 FROM {} t WHERE {})",
                quote(backend, self.target),
                self.key_match(backend)
            )
        } else {
            rows
        }
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "`DbErr::Custom` carries text only, and the conversion's one failure is the negative count the text names"
    )]
    pub(super) async fn count<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        from: &str,
    ) -> Result<u64, DbErr> {
        let row = db
            .query_one_raw(crate::forge::statement(
                backend,
                &format!("SELECT COUNT(*) {from}"),
                Vec::new(),
            ))
            .await?
            .ok_or_else(|| DbErr::RecordNotFound("COUNT(*) returned no row".to_owned()))?;
        let count: i64 = row.try_get_by_index(0)?;

        <u64 as TryFrom<i64>>::try_from(count)
            .map_err(|_| DbErr::Custom(format!("negative row count {count}")))
    }
}

/// `t.<column>` equals `s.<column>`, optionally treating two `NULL`s as equal.
pub(super) fn equal(backend: DatabaseBackend, column: &str, nulls: Nulls) -> String {
    let column = quote(backend, column);
    equal_to(
        backend,
        &format!("t.{column}"),
        &format!("s.{column}"),
        nulls,
    )
}

/// `left` equals `right`, optionally treating two `NULL`s as equal. On `MySQL` both sides are
/// compared as bytes: the Forge key columns are binary-collated while legacy tables use the server
/// default, and comparing two columns of different collations is an error there.
pub(super) fn equal_to(backend: DatabaseBackend, left: &str, right: &str, nulls: Nulls) -> String {
    match (backend, nulls) {
        (DatabaseBackend::MySql, Nulls::Equal) => {
            format!("CAST({left} AS BINARY) <=> CAST({right} AS BINARY)")
        }
        (DatabaseBackend::MySql, Nulls::Distinct) => {
            format!("CAST({left} AS BINARY) = CAST({right} AS BINARY)")
        }
        (DatabaseBackend::Postgres, Nulls::Equal) => format!("{left} IS NOT DISTINCT FROM {right}"),
        (_, Nulls::Equal) => format!("{left} IS {right}"),
        (_, Nulls::Distinct) => format!("{left} = {right}"),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
pub(super) fn quote(backend: DatabaseBackend, identifier: &str) -> String {
    match backend {
        DatabaseBackend::MySql => format!("`{}`", identifier.replace('`', "``")),
        _ => format!("\"{}\"", identifier.replace('"', "\"\"")),
    }
}

pub(super) async fn execute<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    sql: &str,
) -> Result<ExecResult, DbErr> {
    db.execute_raw(crate::forge::statement(backend, sql, Vec::new()))
        .await
}

/// The column names of `table` in the connection's current schema or database.
pub(super) async fn table_columns<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    table: &str,
) -> Result<Vec<String>, DbErr> {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
    )]
    let sql = match backend {
        DatabaseBackend::Postgres => {
            "SELECT column_name::text FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1"
        }
        DatabaseBackend::MySql => {
            "SELECT column_name FROM information_schema.columns \
             WHERE table_schema = DATABASE() AND table_name = ?"
        }
        _ => "SELECT name FROM pragma_table_info(?)",
    };
    let values: Vec<Value> = vec![table.into()];
    db.query_all_raw(crate::forge::statement(backend, sql, values))
        .await?
        .iter()
        .map(|row| row.try_get_by_index::<String>(0))
        .collect()
}
