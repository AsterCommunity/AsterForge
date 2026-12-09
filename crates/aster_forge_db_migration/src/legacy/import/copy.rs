//! The copy itself: inserting the missing rows server-side, keeping their ids.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, ExecResult, Statement};

use super::LegacyImport;
use super::derive::derived_value;
use super::sql::quote;

impl LegacyImport {
    /// Inserts every source row whose primary key is not in the target, server-side, with the
    /// derived columns (computed ones as placeholders). Returns the rows inserted.
    pub(super) async fn copy_missing<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        columns: &[&'static str],
    ) -> Result<u64, DbErr> {
        let mut target_columns: Vec<String> = columns
            .iter()
            .map(|column| quote(backend, column))
            .collect();
        let mut source_values: Vec<String> = columns
            .iter()
            .map(|column| format!("s.{}", quote(backend, column)))
            .collect();
        for derived in self.derived {
            target_columns.push(quote(backend, derived.column));
            source_values.push(derived_value(backend, derived.value));
        }
        Ok(insert_keeping_ids(
            db,
            crate::forge::statement(
                backend,
                &format!(
                    "INSERT INTO {target} ({column_list}) SELECT {source_values} FROM {source} s \
                 WHERE NOT EXISTS (SELECT 1 FROM {target} t WHERE {key_match})",
                    target = quote(backend, self.target),
                    column_list = target_columns.join(", "),
                    source_values = source_values.join(", "),
                    source = quote(backend, &self.legacy_table),
                    key_match = self.key_match(backend),
                ),
                Vec::new(),
            ),
        )
        .await?
        .rows_affected())
    }
}

/// Runs `insert`, an `INSERT` that writes stored ids, keeping ids of `0`: on `MySQL` with an
/// optimizer hint adding `NO_AUTO_VALUE_ON_ZERO` to the session's `sql_mode` for this statement
/// only (otherwise `MySQL` renumbers them), so the pooled connection's session is left as it was
/// on every path. Other backends run it as it is. For imports that copy ids.
///
/// # Errors
///
/// The statement failed, or on `MySQL` the read of `sql_mode` failed or holds something other
/// than mode names; [`DbErr::Custom`] for a statement that does not start with `INSERT `.
pub async fn insert_keeping_ids<C: ConnectionTrait>(
    db: &C,
    mut insert: Statement,
) -> Result<ExecResult, DbErr> {
    let Some(rest) = insert.sql.strip_prefix("INSERT ") else {
        return Err(DbErr::Custom(
            "insert_keeping_ids takes an INSERT statement".to_owned(),
        ));
    };
    if insert.db_backend == DatabaseBackend::MySql {
        insert.sql = format!("INSERT {}{rest}", keep_zero_ids_hint(db).await?);
    }
    db.execute_raw(insert).await
}

/// The `MySQL` optimizer hint of [`insert_keeping_ids`]: the session's `sql_mode` plus
/// `NO_AUTO_VALUE_ON_ZERO`, for one statement.
async fn keep_zero_ids_hint<C: ConnectionTrait>(db: &C) -> Result<String, DbErr> {
    let mode: String = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::MySql,
            "SELECT @@SESSION.sql_mode",
        ))
        .await?
        .map(|row| row.try_get_by_index::<String>(0))
        .transpose()?
        .unwrap_or_default();
    // Mode names are upper-case words; anything else would not be a valid hint literal.
    if !mode
        .bytes()
        .all(|byte| byte.is_ascii_uppercase() || byte == b'_' || byte == b',')
    {
        return Err(DbErr::Custom(format!("unexpected MySQL sql_mode {mode:?}")));
    }
    let mode = if mode.is_empty() {
        "NO_AUTO_VALUE_ON_ZERO".to_owned()
    } else {
        format!("{mode},NO_AUTO_VALUE_ON_ZERO")
    };
    Ok(format!("/*+ SET_VAR(sql_mode = '{mode}') */ "))
}
