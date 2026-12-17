//! Reading the product's legacy users table, and the tables that say which of its accounts have a
//! linked identity or other credentials.

use std::collections::BTreeMap;
#[cfg(feature = "mfa")]
use std::collections::BTreeSet;

use aster_forge_db_migration::PreflightConnection;
use chrono::{DateTime, Utc};
use sea_orm::DbErr;
use sea_orm_migration::prelude::{Alias, Expr, ExprTrait as _, Func, Order, Query};

use super::error::AccountImportError;
use super::{AccountImport, PublicIdSource};

/// The legacy column whose presence says the table was not moved yet.
pub(super) const PASSWORD_HASH: &str = "password_hash";

/// The legacy columns every import reads.
pub(super) const COLUMNS: [&str; 10] = [
    "id",
    "username",
    "email",
    PASSWORD_HASH,
    "status",
    "must_change_password",
    "session_version",
    "email_verified_at",
    "created_at",
    "updated_at",
];

/// One legacy users row, as stored.
#[derive(Clone)]
pub(super) struct SourceRow {
    pub(super) id: i64,
    pub(super) username: Option<String>,
    pub(super) email: Option<String>,
    pub(super) password_hash: Option<String>,
    pub(super) status: Option<String>,
    pub(super) must_change_password: bool,
    pub(super) session_version: i64,
    pub(super) email_verified_at: Option<DateTime<Utc>>,
    pub(super) created_at: DateTime<Utc>,
    pub(super) updated_at: DateTime<Utc>,
    pub(super) public_id: Option<String>,
}

/// Whether the legacy table is still the truth: it exists and has `password_hash`.
pub(super) async fn not_moved(
    import: &AccountImport,
    db: &PreflightConnection<'_>,
) -> Result<bool, DbErr> {
    Ok(db.has_table(import.users).await? && db.has_column(import.users, PASSWORD_HASH).await?)
}

/// Refuses a legacy table without the columns the import reads, or a missing table of linked
/// identities or credentials.
pub(super) async fn check_shape(
    import: &AccountImport,
    db: &PreflightConnection<'_>,
) -> Result<(), AccountImportError> {
    let mut missing = Vec::new();
    for column in import.read_columns() {
        if !db.has_column(import.users, column).await? {
            missing.push(column);
        }
    }
    if !missing.is_empty() {
        return Err(AccountImportError::SourceShape {
            table: import.users,
            missing,
        });
    }
    for table in import.related_tables() {
        if !db.has_table(table.table).await? {
            return Err(AccountImportError::TableMissing { table: table.table });
        }
    }
    Ok(())
}

/// Every legacy row, by id.
pub(super) async fn rows(
    import: &AccountImport,
    db: &PreflightConnection<'_>,
) -> Result<Vec<SourceRow>, DbErr> {
    let mut select = Query::select();
    select
        .columns(import.read_columns().map(Alias::new))
        .from(Alias::new(import.users))
        .order_by(Alias::new("id"), Order::Asc);
    let public_id = match import.public_id {
        PublicIdSource::Generate => None,
        PublicIdSource::Column(column) => Some(column),
    };
    let mut rows = Vec::new();
    for row in db.query_all(db.backend().build(&select)).await? {
        rows.push(SourceRow {
            id: row.try_get("", "id")?,
            username: row.try_get("", "username")?,
            email: row.try_get("", "email")?,
            password_hash: row.try_get("", PASSWORD_HASH)?,
            status: row.try_get("", "status")?,
            must_change_password: row.try_get("", "must_change_password")?,
            session_version: row.try_get("", "session_version")?,
            email_verified_at: row.try_get("", "email_verified_at")?,
            created_at: row.try_get("", "created_at")?,
            updated_at: row.try_get("", "updated_at")?,
            public_id: match public_id {
                Some(column) => row.try_get("", column)?,
                None => None,
            },
        });
    }
    Ok(rows)
}

/// Every legacy row's id.
#[cfg(feature = "mfa")]
pub(super) async fn ids(
    import: &AccountImport,
    db: &PreflightConnection<'_>,
) -> Result<BTreeSet<i64>, DbErr> {
    let mut select = Query::select();
    select
        .column(Alias::new("id"))
        .from(Alias::new(import.users));
    db.query_all(db.backend().build(&select))
        .await?
        .iter()
        .map(|row| row.try_get("", "id"))
        .collect()
}

/// The accounts with at least one linked identity.
pub(super) async fn linked(
    import: &AccountImport,
    db: &PreflightConnection<'_>,
) -> Result<BTreeMap<i64, u64>, DbErr> {
    match import.linked {
        Some(table) => counts(db, table.table, table.column).await,
        None => Ok(BTreeMap::new()),
    }
}

/// Each listed credential table's rows per account, in the order they were listed.
pub(super) async fn credentials(
    import: &AccountImport,
    db: &PreflightConnection<'_>,
) -> Result<Vec<BTreeMap<i64, u64>>, DbErr> {
    let mut all = Vec::with_capacity(import.credentials.len());
    for listed in &import.credentials {
        all.push(counts(db, listed.table, listed.column).await?);
    }
    Ok(all)
}

/// Rows of `table` per value of `column`, without `NULL`.
async fn counts(
    db: &PreflightConnection<'_>,
    table: &'static str,
    column: &'static str,
) -> Result<BTreeMap<i64, u64>, DbErr> {
    let mut select = Query::select();
    select
        .column(Alias::new(column))
        .expr_as(Func::count(Expr::col(Alias::new(column))), Alias::new("n"))
        .from(Alias::new(table))
        .and_where(Expr::col(Alias::new(column)).is_not_null())
        .group_by_col(Alias::new(column));
    let mut counts = BTreeMap::new();
    for row in db.query_all(db.backend().build(&select)).await? {
        let account: i64 = row.try_get("", column)?;
        let count: i64 = row.try_get("", "n")?;
        counts.insert(account, count.unsigned_abs());
    }
    Ok(counts)
}
