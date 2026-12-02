//! Moving the rows of a legacy table into its `aster_forge_*` table.

use std::collections::BTreeSet;

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, ExecResult, Statement, TransactionTrait, Value,
};

/// How the rows of one legacy table map into its `aster_forge_*` table.
///
/// Build one with the constructor of the table ([`Self::runtime_leases`],
/// [`Self::scheduled_tasks`], [`Self::mail_outbox`], [`Self::audit_logs`],
/// [`Self::system_config`]), optionally point it at another source table name with
/// [`Self::from_table`], and call [`Self::run`] (or [`Self::discard`]) from a product migration:
///
/// ```ignore
/// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
///     aster_forge_db_migration::legacy::LegacyImport::audit_logs().run(manager).await?;
///     Ok(())
/// }
/// ```
#[derive(Clone, Debug)]
pub struct LegacyImport {
    legacy_table: String,
    target: &'static str,
    /// Columns every legacy table of this kind has, copied into same-named target columns.
    columns: &'static [&'static str],
    /// Columns some legacy tables have (copied when present).
    optional_columns: &'static [&'static str],
    /// Primary key columns: a source row whose key is already in the target counts as imported.
    key: &'static [&'static str],
    /// Other unique keys of the target, checked for conflicts before anything changes.
    unique: &'static [&'static [&'static str]],
    /// An auto-increment key whose `PostgreSQL` sequence must move past the imported values.
    serial: Option<&'static str>,
    /// Source rows left behind and dropped with the legacy table: `column = value`. Only the
    /// mail outbox uses it, for rows a stopped instance was sending.
    dropped: Option<(&'static str, &'static str)>,
}

/// The status of a mail outbox row claimed by a dispatcher (`MailOutboxStatus::Processing`).
#[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
const MAIL_OUTBOX_PROCESSING_STATUS: &str = "processing";

/// What [`LegacyImport::run`] or [`LegacyImport::discard`] did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LegacyImportOutcome {
    /// There is no legacy table (already imported and dropped, or the product never had it).
    NoLegacyTable,
    /// Rows were copied and the legacy table dropped. `already_present` rows were in the target
    /// from an earlier, interrupted run.
    Imported {
        /// Rows inserted now.
        inserted: u64,
        /// Rows found already imported.
        already_present: u64,
    },
    /// The legacy table was dropped without importing (short-lived state).
    Discarded,
}

/// Why [`LegacyImport::run`] refused or failed. Except for [`Self::Database`], nothing was
/// changed: the checks run before the copy, and the copy rolls back unless it verifies.
#[derive(Debug, thiserror::Error)]
pub enum LegacyImportError {
    /// The legacy table is the Forge table itself (a `from_table` naming the target): refused
    /// before anything changes, since dropping the source would drop the Forge table.
    #[error("legacy table {table} is the Forge table itself")]
    SameTable {
        /// The table named as both source and target.
        table: String,
    },
    /// The Forge table does not exist: the Forge migrations did not run first.
    #[error(
        "Forge table {target} does not exist; run the migrations through run_product_migrations"
    )]
    TargetMissing {
        /// The missing `aster_forge_*` table.
        target: &'static str,
    },
    /// The legacy table does not have the shape this import maps.
    #[error(
        "legacy table {legacy_table} does not have the expected shape (missing columns: {missing:?}; \
         columns no Forge column takes: {unexpected:?})"
    )]
    ShapeMismatch {
        /// The legacy table.
        legacy_table: String,
        /// Expected columns it lacks.
        missing: Vec<String>,
        /// Columns it has that the import would drop.
        unexpected: Vec<String>,
    },
    /// Legacy rows collide on a unique key with different rows already in the Forge table.
    #[error("{rows} rows of {legacy_table} collide with existing rows of {target} on {key:?}")]
    Conflicts {
        /// The legacy table.
        legacy_table: String,
        /// The Forge table.
        target: &'static str,
        /// The colliding unique key.
        key: Vec<String>,
        /// How many legacy rows collide.
        rows: u64,
    },
    /// The copy did not insert exactly the missing rows; it was rolled back.
    #[error("copying {legacy_table} inserted {inserted} rows instead of {expected}; rolled back")]
    CountMismatch {
        /// The legacy table.
        legacy_table: String,
        /// Rows that should have been inserted.
        expected: u64,
        /// Rows actually inserted.
        inserted: u64,
    },
    /// After the copy, legacy rows were still missing from the Forge table; rolled back.
    #[error(
        "{missing} rows of {legacy_table} are missing from {target} after the copy; rolled back"
    )]
    Incomplete {
        /// The legacy table.
        legacy_table: String,
        /// The Forge table.
        target: &'static str,
        /// Rows not found in the target.
        missing: u64,
    },
    /// A statement failed.
    #[error(transparent)]
    Database(#[from] DbErr),
}

impl From<LegacyImportError> for DbErr {
    fn from(error: LegacyImportError) -> Self {
        match error {
            LegacyImportError::Database(error) => error,
            other => Self::Migration(other.to_string()),
        }
    }
}

impl LegacyImport {
    /// `runtime_leases` into `aster_forge_runtime_leases`. Leases are short-lived: prefer
    /// [`Self::discard`] (the adoption release stops every old instance, so no holder survives).
    #[must_use]
    pub fn runtime_leases() -> Self {
        Self {
            legacy_table: super::RUNTIME_LEASES_TABLE.to_owned(),
            target: aster_forge_db::schema::runtime_leases::TABLE,
            columns: &[
                super::RUNTIME_LEASE_ID_COLUMN,
                super::RUNTIME_LEASE_OWNER_ID_COLUMN,
                super::RUNTIME_LEASE_EXPIRES_AT_COLUMN,
                super::RUNTIME_LEASE_LAST_RENEWED_AT_COLUMN,
                super::RUNTIME_LEASE_CREATED_AT_COLUMN,
                super::RUNTIME_LEASE_UPDATED_AT_COLUMN,
            ],
            optional_columns: &[super::RUNTIME_LEASE_GENERATION_COLUMN],
            key: &[super::RUNTIME_LEASE_ID_COLUMN],
            unique: &[],
            serial: None,
            dropped: None,
        }
    }

    /// `scheduled_tasks` into `aster_forge_scheduled_tasks` (keeps each task's next run).
    #[cfg(feature = "scheduled-task")]
    #[must_use]
    pub fn scheduled_tasks() -> Self {
        Self {
            legacy_table: super::SCHEDULED_TASKS_TABLE.to_owned(),
            target: aster_forge_db::schema::scheduled_tasks::TABLE,
            columns: &[
                super::SCHEDULED_TASK_ID_COLUMN,
                super::SCHEDULED_TASK_NAMESPACE_COLUMN,
                super::SCHEDULED_TASK_NAME_COLUMN,
                super::SCHEDULED_TASK_DISPLAY_NAME_COLUMN,
                super::SCHEDULED_TASK_NEXT_RUN_AT_COLUMN,
                super::SCHEDULED_TASK_CLAIM_OWNER_ID_COLUMN,
                super::SCHEDULED_TASK_CLAIM_EXPIRES_AT_COLUMN,
                super::SCHEDULED_TASK_LAST_CLAIMED_AT_COLUMN,
                super::SCHEDULED_TASK_LAST_FINISHED_AT_COLUMN,
                super::SCHEDULED_TASK_CREATED_AT_COLUMN,
                super::SCHEDULED_TASK_UPDATED_AT_COLUMN,
            ],
            optional_columns: &[],
            key: &[super::SCHEDULED_TASK_ID_COLUMN],
            unique: &[&[
                super::SCHEDULED_TASK_NAMESPACE_COLUMN,
                super::SCHEDULED_TASK_NAME_COLUMN,
            ]],
            serial: None,
            dropped: None,
        }
    }

    /// `mail_outbox` into `aster_forge_mail_outbox` (ids kept).
    ///
    /// Pending, retry, sent, failed and superseded rows are imported as they are; the new
    /// `supersede_key`, `correlation_id` and `claim_token` columns stay `NULL` (a legacy row is
    /// never superseded and has no correlation id). `processing` rows are dropped: a stopped
    /// instance was sending them, and whether the mail left is unknown. The user requests it
    /// again. Run the upgrade in a maintenance window so few rows are in flight; the import logs
    /// how many it dropped.
    #[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
    #[must_use]
    pub fn mail_outbox() -> Self {
        Self {
            legacy_table: super::MAIL_OUTBOX_TABLE.to_owned(),
            target: aster_forge_db::schema::mail_outbox::TABLE,
            columns: &[
                super::MAIL_OUTBOX_ID_COLUMN,
                super::MAIL_OUTBOX_TEMPLATE_CODE_COLUMN,
                super::MAIL_OUTBOX_TO_ADDRESS_COLUMN,
                super::MAIL_OUTBOX_TO_NAME_COLUMN,
                super::MAIL_OUTBOX_PAYLOAD_JSON_COLUMN,
                super::MAIL_OUTBOX_STATUS_COLUMN,
                super::MAIL_OUTBOX_ATTEMPT_COUNT_COLUMN,
                super::MAIL_OUTBOX_NEXT_ATTEMPT_AT_COLUMN,
                super::MAIL_OUTBOX_PROCESSING_STARTED_AT_COLUMN,
                super::MAIL_OUTBOX_SENT_AT_COLUMN,
                super::MAIL_OUTBOX_LAST_ERROR_COLUMN,
                super::MAIL_OUTBOX_CREATED_AT_COLUMN,
                super::MAIL_OUTBOX_UPDATED_AT_COLUMN,
            ],
            optional_columns: &[],
            key: &[super::MAIL_OUTBOX_ID_COLUMN],
            unique: &[],
            serial: Some(super::MAIL_OUTBOX_ID_COLUMN),
            dropped: Some((
                super::MAIL_OUTBOX_STATUS_COLUMN,
                MAIL_OUTBOX_PROCESSING_STATUS,
            )),
        }
    }

    /// `audit_logs` into `aster_forge_audit_logs` (ids kept).
    #[cfg(feature = "audit-log")]
    #[must_use]
    pub fn audit_logs() -> Self {
        Self {
            legacy_table: super::AUDIT_LOGS_TABLE.to_owned(),
            target: aster_forge_db::schema::audit_logs::TABLE,
            columns: &[
                super::AUDIT_LOG_ID_COLUMN,
                super::AUDIT_LOG_USER_ID_COLUMN,
                super::AUDIT_LOG_ACTION_COLUMN,
                super::AUDIT_LOG_ENTITY_TYPE_COLUMN,
                super::AUDIT_LOG_ENTITY_ID_COLUMN,
                super::AUDIT_LOG_ENTITY_NAME_COLUMN,
                super::AUDIT_LOG_DETAILS_COLUMN,
                super::AUDIT_LOG_IP_ADDRESS_COLUMN,
                super::AUDIT_LOG_USER_AGENT_COLUMN,
                super::AUDIT_LOG_CREATED_AT_COLUMN,
            ],
            optional_columns: &[],
            key: &[super::AUDIT_LOG_ID_COLUMN],
            unique: &[],
            serial: Some(super::AUDIT_LOG_ID_COLUMN),
            dropped: None,
        }
    }

    /// `system_config` into `aster_forge_system_config` (ids kept).
    #[cfg(feature = "system-config")]
    #[must_use]
    pub fn system_config() -> Self {
        Self {
            legacy_table: super::SYSTEM_CONFIG_TABLE.to_owned(),
            target: aster_forge_db::schema::system_config::TABLE,
            columns: &[
                super::SYSTEM_CONFIG_ID_COLUMN,
                super::SYSTEM_CONFIG_KEY_COLUMN,
                super::SYSTEM_CONFIG_VALUE_COLUMN,
                super::SYSTEM_CONFIG_VALUE_TYPE_COLUMN,
                super::SYSTEM_CONFIG_REQUIRES_RESTART_COLUMN,
                super::SYSTEM_CONFIG_IS_SENSITIVE_COLUMN,
                super::SYSTEM_CONFIG_SOURCE_COLUMN,
                super::SYSTEM_CONFIG_VISIBILITY_COLUMN,
                super::SYSTEM_CONFIG_NAMESPACE_COLUMN,
                super::SYSTEM_CONFIG_CATEGORY_COLUMN,
                super::SYSTEM_CONFIG_DESCRIPTION_COLUMN,
                super::SYSTEM_CONFIG_UPDATED_AT_COLUMN,
                super::SYSTEM_CONFIG_UPDATED_BY_COLUMN,
            ],
            optional_columns: &[],
            key: &[super::SYSTEM_CONFIG_ID_COLUMN],
            unique: &[&[super::SYSTEM_CONFIG_KEY_COLUMN]],
            serial: Some(super::SYSTEM_CONFIG_ID_COLUMN),
            dropped: None,
        }
    }

    /// Reads the legacy rows from `table` instead of the default legacy name.
    #[must_use]
    pub fn from_table(mut self, table: impl Into<String>) -> Self {
        self.legacy_table = table.into();
        self
    }

    /// The legacy table read.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.legacy_table
    }

    /// The `aster_forge_*` table written.
    #[must_use]
    pub const fn target(&self) -> &'static str {
        self.target
    }

    /// Copies the legacy rows into the Forge table, then drops the legacy table.
    ///
    /// 1. Checks before changing anything: the Forge table exists, the legacy table has exactly
    ///    the mapped columns, and no legacy row collides on a unique key with a different row
    ///    already in the Forge table.
    /// 2. In one transaction, server-side (`INSERT ... SELECT`, no row passes through the
    ///    application): inserts every legacy row whose primary key is not in the Forge table yet,
    ///    checks that exactly those rows were inserted and that every legacy row is now present,
    ///    and rolls back otherwise. On `PostgreSQL` the key sequence moves past the copied ids.
    /// 3. Drops the legacy table last (on `MySQL` that is non-transactional DDL, so it happens
    ///    only after everything verified).
    ///
    /// Idempotent: a rerun after it finished finds no legacy table; a rerun after an
    /// interruption between the copy and the drop finds every row already present and only
    /// drops the table.
    ///
    /// # Errors
    ///
    /// The [`LegacyImportError`] checks; [`LegacyImportError::Database`] for a failed statement.
    #[expect(
        clippy::disallowed_methods,
        reason = "a migration reports DbErr; the import verifies its rows inside the transaction, \
                  and an unknown commit outcome is safe: a rerun finds the copied rows present"
    )]
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<LegacyImportOutcome, LegacyImportError> {
        self.refuse_same_table()?;
        if !manager.has_table(&self.legacy_table).await? {
            return Ok(LegacyImportOutcome::NoLegacyTable);
        }
        if !manager.has_table(self.target).await? {
            return Err(LegacyImportError::TargetMissing {
                target: self.target,
            });
        }
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        let columns = self.mapped_columns(db, backend).await?;
        self.check_conflicts(db, backend, &columns).await?;

        let transaction = db.begin().await?;
        // `total` excludes the dropped rows: the count check compares the kept source rows with
        // the inserted and already present ones.
        let total = self
            .count(&transaction, backend, &self.source_rows(backend, false))
            .await?;
        let dropped = match self.dropped_rows(backend) {
            Some(rows) => self.count(&transaction, backend, &rows).await?,
            None => 0,
        };
        let already_present = self
            .count(&transaction, backend, &self.source_rows(backend, true))
            .await?;
        let expected = total - already_present;
        let hint = if backend == DatabaseBackend::MySql {
            keep_zero_ids_hint(&transaction).await?
        } else {
            String::new()
        };
        let inserted = execute(
            &transaction,
            backend,
            &self.copy_statement(backend, &columns, &hint),
        )
        .await?
        .rows_affected();
        if inserted != expected {
            transaction.rollback().await?;
            return Err(LegacyImportError::CountMismatch {
                legacy_table: self.legacy_table.clone(),
                expected,
                inserted,
            });
        }
        let missing = total
            - self
                .count(&transaction, backend, &self.source_rows(backend, true))
                .await?;
        if missing != 0 {
            transaction.rollback().await?;
            return Err(LegacyImportError::Incomplete {
                legacy_table: self.legacy_table.clone(),
                target: self.target,
                missing,
            });
        }
        if let (DatabaseBackend::Postgres, Some(serial)) = (backend, self.serial) {
            execute(
                &transaction,
                backend,
                &format!(
                    "SELECT setval(pg_get_serial_sequence('{target}', '{serial}'), \
                     GREATEST(COALESCE((SELECT MAX({column}) FROM {quoted}), 0), 0) + 1, false)",
                    target = self.target,
                    column = quote(backend, serial),
                    quoted = quote(backend, self.target),
                ),
            )
            .await?;
        }
        transaction.commit().await?;
        self.drop_source(manager).await?;
        tracing::info!(
            legacy_table = %self.legacy_table,
            target = self.target,
            inserted,
            already_present,
            dropped,
            "imported a legacy Forge table"
        );
        Ok(LegacyImportOutcome::Imported {
            inserted,
            already_present,
        })
    }

    /// `INSERT … SELECT` of the kept source rows whose key is not in the target yet.
    fn copy_statement(&self, backend: DatabaseBackend, columns: &[&str], hint: &str) -> String {
        let column_list = columns
            .iter()
            .map(|column| quote(backend, column))
            .collect::<Vec<_>>()
            .join(", ");
        let source_columns = columns
            .iter()
            .map(|column| format!("s.{}", quote(backend, column)))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "INSERT {hint}INTO {target} ({column_list}) SELECT {source_columns} FROM {source} s \
             WHERE {kept} AND NOT EXISTS (SELECT 1 FROM {target} t WHERE {key_match})",
            target = quote(backend, self.target),
            source = quote(backend, &self.legacy_table),
            kept = self.kept(backend),
            key_match = self.key_match(backend),
        )
    }

    /// Drops the legacy table without importing it: for short-lived state (leases, login flows,
    /// pending tokens) that the adoption release may lose. Idempotent.
    ///
    /// # Errors
    ///
    /// [`LegacyImportError::Database`] when the catalog query or the drop fails.
    pub async fn discard(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<LegacyImportOutcome, LegacyImportError> {
        self.refuse_same_table()?;
        if !manager.has_table(&self.legacy_table).await? {
            return Ok(LegacyImportOutcome::NoLegacyTable);
        }
        self.drop_source(manager).await?;
        Ok(LegacyImportOutcome::Discarded)
    }

    fn refuse_same_table(&self) -> Result<(), LegacyImportError> {
        if self.legacy_table.eq_ignore_ascii_case(self.target) {
            return Err(LegacyImportError::SameTable {
                table: self.legacy_table.clone(),
            });
        }
        Ok(())
    }

    async fn drop_source(&self, manager: &SchemaManager<'_>) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(self.legacy_table.as_str()))
                    .if_exists()
                    .to_owned(),
            )
            .await
    }

    /// The columns to copy: every expected column plus the optional ones present. Refuses a
    /// source that lacks an expected column or has one the copy would drop.
    async fn mapped_columns<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<Vec<&'static str>, LegacyImportError> {
        // `PostgreSQL` keeps quoted names case-sensitive: `"ACTION"` next to `action` is another
        // column, which must count as unexpected. `MySQL` and `SQLite` compare names without case.
        let present: BTreeSet<String> = table_columns(db, backend, &self.legacy_table)
            .await?
            .into_iter()
            .map(|column| {
                if backend == DatabaseBackend::Postgres {
                    column
                } else {
                    column.to_ascii_lowercase()
                }
            })
            .collect();
        let known: BTreeSet<&str> = self
            .columns
            .iter()
            .chain(self.optional_columns)
            .copied()
            .collect();
        let missing: Vec<String> = self
            .columns
            .iter()
            .filter(|column| !present.contains(**column))
            .map(|column| (*column).to_owned())
            .collect();
        let unexpected: Vec<String> = present
            .iter()
            .filter(|column| !known.contains(column.as_str()))
            .cloned()
            .collect();
        if !missing.is_empty() || !unexpected.is_empty() {
            return Err(LegacyImportError::ShapeMismatch {
                legacy_table: self.legacy_table.clone(),
                missing,
                unexpected,
            });
        }
        Ok(self
            .columns
            .iter()
            .chain(
                self.optional_columns
                    .iter()
                    .filter(|column| present.contains(**column)),
            )
            .copied()
            .collect())
    }

    /// Refuses legacy rows that would collide with different target rows: on a unique key with
    /// another primary key, or on the primary key with other content (an already imported row
    /// must be identical, so a rerun stays idempotent).
    async fn check_conflicts<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        columns: &[&'static str],
    ) -> Result<(), LegacyImportError> {
        let same_content = columns
            .iter()
            .map(|column| equal(backend, column, true))
            .collect::<Vec<_>>()
            .join(" AND ");
        let mut checks: Vec<(Vec<String>, String)> = self
            .unique
            .iter()
            .map(|unique| {
                let same_unique = unique
                    .iter()
                    .map(|column| equal(backend, column, false))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                (
                    unique.iter().map(|column| (*column).to_owned()).collect(),
                    format!("{same_unique} AND NOT ({})", self.key_match(backend)),
                )
            })
            .collect();
        checks.push((
            self.key.iter().map(|column| (*column).to_owned()).collect(),
            format!("{} AND NOT ({same_content})", self.key_match(backend)),
        ));
        for (key, collides) in checks {
            let rows = self
                .count(
                    db,
                    backend,
                    &format!(
                        "FROM {source} s WHERE {kept} \
                         AND EXISTS (SELECT 1 FROM {target} t WHERE {collides})",
                        source = quote(backend, &self.legacy_table),
                        target = quote(backend, self.target),
                        kept = self.kept(backend),
                    ),
                )
                .await?;
            if rows > 0 {
                return Err(LegacyImportError::Conflicts {
                    legacy_table: self.legacy_table.clone(),
                    target: self.target,
                    key,
                    rows,
                });
            }
        }
        Ok(())
    }

    /// `t.<key> = s.<key>` for every primary key column.
    fn key_match(&self, backend: DatabaseBackend) -> String {
        self.key
            .iter()
            .map(|column| equal(backend, column, false))
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// `FROM <source> s`, optionally only the rows already in the target.
    fn source_rows(&self, backend: DatabaseBackend, present_in_target: bool) -> String {
        let rows = format!(
            "FROM {} s WHERE {}",
            quote(backend, &self.legacy_table),
            self.kept(backend)
        );
        if present_in_target {
            format!(
                "{rows} AND EXISTS (SELECT 1 FROM {} t WHERE {})",
                quote(backend, self.target),
                self.key_match(backend)
            )
        } else {
            rows
        }
    }

    /// The condition on `s` that keeps a source row: everything but the dropped rows.
    fn kept(&self, backend: DatabaseBackend) -> String {
        match self.dropped {
            Some((column, value)) => format!("s.{} <> '{value}'", quote(backend, column)),
            None => "1 = 1".to_owned(),
        }
    }

    /// The source rows the import leaves behind (dropped with the legacy table).
    fn dropped_rows(&self, backend: DatabaseBackend) -> Option<String> {
        self.dropped.map(|(column, value)| {
            format!(
                "FROM {} s WHERE s.{} = '{value}'",
                quote(backend, &self.legacy_table),
                quote(backend, column)
            )
        })
    }

    async fn count<C: ConnectionTrait>(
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

/// A `MySQL` optimizer hint that keeps stored `AUTO_INCREMENT` ids of `0` for one statement:
/// the session's `sql_mode` plus `NO_AUTO_VALUE_ON_ZERO` (otherwise `MySQL` renumbers them).
/// Statement-scoped, so the pooled connection's session is left as it was on every path.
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

async fn execute<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    sql: &str,
) -> Result<ExecResult, DbErr> {
    db.execute_raw(crate::forge::statement(backend, sql, Vec::new()))
        .await
}

/// The column names of `table` in the connection's current schema or database.
async fn table_columns<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    table: &str,
) -> Result<Vec<String>, DbErr> {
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

/// `t.<column>` equals `s.<column>`, optionally treating two `NULL`s as equal. On `MySQL` both
/// sides are compared as bytes: the Forge key columns are binary-collated while legacy tables use
/// the server default, and comparing two columns of different collations is an error there.
fn equal(backend: DatabaseBackend, column: &str, null_safe: bool) -> String {
    let column = quote(backend, column);
    match (backend, null_safe) {
        (DatabaseBackend::MySql, true) => {
            format!("CAST(t.{column} AS BINARY) <=> CAST(s.{column} AS BINARY)")
        }
        (DatabaseBackend::MySql, false) => {
            format!("CAST(t.{column} AS BINARY) = CAST(s.{column} AS BINARY)")
        }
        (DatabaseBackend::Postgres, true) => format!("t.{column} IS NOT DISTINCT FROM s.{column}"),
        (_, true) => format!("t.{column} IS s.{column}"),
        (_, false) => format!("t.{column} = s.{column}"),
    }
}

fn quote(backend: DatabaseBackend, identifier: &str) -> String {
    match backend {
        DatabaseBackend::MySql => format!("`{}`", identifier.replace('`', "``")),
        _ => format!("\"{}\"", identifier.replace('"', "\"\"")),
    }
}
