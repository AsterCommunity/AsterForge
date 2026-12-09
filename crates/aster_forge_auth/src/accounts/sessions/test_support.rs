//! Test-only: the check a product's tests run on its per-session extras table (feature
//! `test-support`).

use sea_orm::{ConnectionTrait as _, DatabaseBackend, Statement};

use super::Sessions;
use crate::SESSIONS_TABLE;
use crate::accounts::error::Result;

/// How a product table's column keys to the sessions table ([`Sessions::extras_key`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtrasKey {
    /// A foreign key with `ON DELETE CASCADE`: the cleanup deletes the extras with their
    /// session. The only right answer.
    Cascade,
    /// A foreign key with another delete action (`RESTRICT`, `NO ACTION`, `SET NULL`,
    /// `SET DEFAULT`, as the database names it): the cleanup fails on every ended session that
    /// has extras, so nothing is cleaned.
    Other(String),
    /// No foreign key from the column to the sessions table: extras outlive their session.
    Missing,
}

impl Sessions {
    /// How the product's `table`.`column` keys to the sessions table, read from the database's
    /// catalog. A product's tests assert [`ExtrasKey::Cascade`] for its per-session extras.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::Database`](crate::accounts::AccountStoreError::Database) when the
    /// catalog query fails.
    pub async fn extras_key(&self, table: &str, column: &str) -> Result<ExtrasKey> {
        let backend = self.db().get_database_backend();
        let query = match backend {
            DatabaseBackend::Postgres => Statement::from_sql_and_values(
                backend,
                "SELECT CASE c.confdeltype WHEN 'c' THEN 'CASCADE' WHEN 'r' THEN 'RESTRICT' \
                 WHEN 'a' THEN 'NO ACTION' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' \
                 ELSE c.confdeltype::text END \
                 FROM pg_constraint c \
                 JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY (c.conkey) \
                 WHERE c.contype = 'f' AND c.conrelid = to_regclass($1) \
                 AND c.confrelid = to_regclass($2) AND a.attname = $3",
                [table.into(), SESSIONS_TABLE.into(), column.into()],
            ),
            DatabaseBackend::MySql => Statement::from_sql_and_values(
                backend,
                "SELECT r.DELETE_RULE FROM information_schema.REFERENTIAL_CONSTRAINTS r \
                 JOIN information_schema.KEY_COLUMN_USAGE k \
                 ON k.CONSTRAINT_SCHEMA = r.CONSTRAINT_SCHEMA \
                 AND k.CONSTRAINT_NAME = r.CONSTRAINT_NAME AND k.TABLE_NAME = r.TABLE_NAME \
                 WHERE r.CONSTRAINT_SCHEMA = DATABASE() AND k.TABLE_NAME = ? \
                 AND k.REFERENCED_TABLE_NAME = ? AND k.COLUMN_NAME = ?",
                [table.into(), SESSIONS_TABLE.into(), column.into()],
            ),
            _ => Statement::from_sql_and_values(
                backend,
                "SELECT on_delete FROM pragma_foreign_key_list(?) \
                 WHERE \"table\" = ? COLLATE NOCASE AND \"from\" = ?",
                [table.into(), SESSIONS_TABLE.into(), column.into()],
            ),
        };
        let mut actions = Vec::new();
        for row in self.db().query_all_raw(query).await? {
            actions.push(row.try_get_by_index::<String>(0)?);
        }
        if actions.is_empty() {
            return Ok(ExtrasKey::Missing);
        }
        Ok(actions
            .into_iter()
            .find(|action| !action.eq_ignore_ascii_case("CASCADE"))
            .map_or(ExtrasKey::Cascade, ExtrasKey::Other))
    }
}
