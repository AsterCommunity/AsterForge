//! The legacy (pre-`aster_forge_`) `scheduled_tasks` table and its import into
//! `aster_forge_scheduled_tasks`, and the products' `background_tasks` tables and their import
//! into `aster_forge_tasks` ([`import_tasks`], #695) (feature `migrations`).
//!
//! **Frozen.** Before Forge owned the table in its own migration set, products created
//! `scheduled_tasks` in their own migrations with builders Forge exported. This module keeps
//! those builders and names byte for byte (a test pins their SQL on every backend) for two uses:
//!
//! - products' **already shipped** migrations, which keep producing the legacy table they always
//!   produced (only their import path changed, to this module); and
//! - the source shape of [`import`], which moves the rows into `aster_forge_scheduled_tasks`.
//!
//! Never change anything here, and never use the builders in new migrations.
//!
//! **Adoption.** A product adopts the Forge table with one ordinary product migration appended to
//! its own list (it runs after the Forge migrations, which `run_product_migrations` always runs
//! first): `import(&renames).run(manager)` moves every legacy task from its old namespace
//! (`aster_drive`) to the product's reverse-DNS namespace (`com.astercosm.drive`), copies the
//! catalog, keeping each task's next run, and drops the legacy table; on a fresh install the
//! legacy migration creates an empty table and the import drops it. See
//! `aster_forge_db_migration::legacy` for the guarantees of the copy and the hard cutover the
//! adoption release needs.
//!
//! TODO(1.0): this module keeps the frozen legacy `scheduled_tasks` builders and their import for
//! products' shipped migrations, together with `aster_forge_db_migration::legacy`; remove when
//! every product has squashed its migration history into a baseline (#399).

#![expect(
    clippy::disallowed_methods,
    reason = "frozen legacy DDL: these builders reproduce the products' released tables byte for byte, raw column types included (#713)"
)]

use std::collections::BTreeMap;

use aster_forge_db::DbError;
use aster_forge_db::transaction;
use aster_forge_db_migration::legacy::{LegacyImport, LegacyImportError, LegacyImportOutcome};
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::SchemaManager;
use sea_orm_migration::sea_orm::sea_query::{
    Alias, ColumnDef, Expr, ExprTrait, Index, IndexCreateStatement, Query, Table,
    TableCreateStatement, TableDropStatement,
};
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, DbErr};

use crate::{ScheduledTaskKey, ScheduledTaskName, ScheduledTaskNameError};

mod tasks;

pub use tasks::{LegacyTaskTable, SubjectColumn, import_tasks};

/// Scheduled task table name.
pub const SCHEDULED_TASKS_TABLE: &str = "scheduled_tasks";
/// Stable row identifier column.
pub const SCHEDULED_TASK_ID_COLUMN: &str = "task_id";
/// Product namespace column.
pub const SCHEDULED_TASK_NAMESPACE_COLUMN: &str = "namespace";
/// Product task name column.
pub const SCHEDULED_TASK_NAME_COLUMN: &str = "task_name";
/// Operator-facing display name column.
pub const SCHEDULED_TASK_DISPLAY_NAME_COLUMN: &str = "display_name";
/// Next due timestamp column.
pub const SCHEDULED_TASK_NEXT_RUN_AT_COLUMN: &str = "next_run_at";
/// Current claim owner column.
pub const SCHEDULED_TASK_CLAIM_OWNER_ID_COLUMN: &str = "claim_owner_id";
/// Current claim expiry column.
pub const SCHEDULED_TASK_CLAIM_EXPIRES_AT_COLUMN: &str = "claim_expires_at";
/// Last claim timestamp column.
pub const SCHEDULED_TASK_LAST_CLAIMED_AT_COLUMN: &str = "last_claimed_at";
/// Last completion timestamp column.
pub const SCHEDULED_TASK_LAST_FINISHED_AT_COLUMN: &str = "last_finished_at";
/// Row creation timestamp column.
pub const SCHEDULED_TASK_CREATED_AT_COLUMN: &str = "created_at";
/// Row update timestamp column.
pub const SCHEDULED_TASK_UPDATED_AT_COLUMN: &str = "updated_at";
/// Unique index name for one task per namespace/name pair.
pub const SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX: &str =
    "idx_scheduled_tasks_namespace_name_unique";
/// Index name for due-time claim scans.
pub const SCHEDULED_TASK_NEXT_RUN_INDEX: &str = "idx_scheduled_tasks_next_run";

/// Builds the shared `scheduled_tasks` table creation statement.
#[must_use]
pub fn create_scheduled_tasks_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(scheduled_tasks_table())
        .if_not_exists()
        .col(
            ColumnDef::new(scheduled_task_id())
                .string_len(191)
                .not_null()
                .primary_key(),
        )
        .col(
            ColumnDef::new(scheduled_task_namespace())
                .string_len(64)
                .not_null(),
        )
        .col(
            ColumnDef::new(scheduled_task_name())
                .string_len(128)
                .not_null(),
        )
        .col(
            ColumnDef::new(scheduled_task_display_name())
                .string_len(191)
                .not_null(),
        )
        .col(utc_datetime_column(backend, scheduled_task_next_run_at()).not_null())
        .col(
            ColumnDef::new(scheduled_task_claim_owner_id())
                .string_len(191)
                .null(),
        )
        .col(utc_datetime_column(backend, scheduled_task_claim_expires_at()).null())
        .col(utc_datetime_column(backend, scheduled_task_last_claimed_at()).null())
        .col(utc_datetime_column(backend, scheduled_task_last_finished_at()).null())
        .col(utc_datetime_column(backend, scheduled_task_created_at()).not_null())
        .col(utc_datetime_column(backend, scheduled_task_updated_at()).not_null())
        .to_owned()
}

/// Builds the shared `scheduled_tasks` table drop statement.
#[must_use]
pub fn drop_scheduled_tasks_table() -> TableDropStatement {
    Table::drop()
        .table(scheduled_tasks_table())
        .if_exists()
        .to_owned()
}

/// Builds the unique index for one scheduled task per namespace/name pair.
#[must_use]
pub fn create_scheduled_tasks_namespace_name_unique_index() -> IndexCreateStatement {
    Index::create()
        .name(SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX)
        .table(scheduled_tasks_table())
        .col(scheduled_task_namespace())
        .col(scheduled_task_name())
        .unique()
        .if_not_exists()
        .to_owned()
}

/// Builds the due-time index used by scheduled task claim checks.
#[must_use]
pub fn create_scheduled_tasks_next_run_index() -> IndexCreateStatement {
    Index::create()
        .name(SCHEDULED_TASK_NEXT_RUN_INDEX)
        .table(scheduled_tasks_table())
        .col(scheduled_task_next_run_at())
        .if_not_exists()
        .to_owned()
}

/// The width of the legacy `namespace` column: a renamed namespace must fit it, because the
/// rename happens in the legacy table before the copy.
const LEGACY_NAMESPACE_MAX_LEN: usize = 64;

/// One legacy namespace and the reverse-DNS namespace its tasks move to, for [`import`].
///
/// ```
/// use aster_forge_tasks::legacy::NamespaceRename;
/// use aster_forge_utils::reverse_dns::ReverseDns;
///
/// const DRIVE: NamespaceRename =
///     NamespaceRename::new("aster_drive", ReverseDns::new("com.astercosm.drive"));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceRename {
    legacy: &'static str,
    namespace: ReverseDns,
}

impl NamespaceRename {
    /// Tasks stored under `legacy` move to `namespace`.
    #[must_use]
    pub const fn new(legacy: &'static str, namespace: ReverseDns) -> Self {
        Self { legacy, namespace }
    }
}

/// `scheduled_tasks` into `aster_forge_scheduled_tasks`, keeping each task's next run and moving
/// each legacy namespace to its reverse-DNS namespace (`renames`, supplied by the product). Call
/// [`ScheduledTaskImport::run`] from a product migration; [`ScheduledTaskImport::from_table`]
/// reads another legacy table name.
#[must_use]
pub fn import(renames: &[NamespaceRename]) -> ScheduledTaskImport {
    ScheduledTaskImport {
        renames: renames.to_vec(),
        copy: LegacyImport::new(
            SCHEDULED_TASKS_TABLE,
            super::names::TABLE,
            &[
                SCHEDULED_TASK_ID_COLUMN,
                SCHEDULED_TASK_NAMESPACE_COLUMN,
                SCHEDULED_TASK_NAME_COLUMN,
                SCHEDULED_TASK_DISPLAY_NAME_COLUMN,
                SCHEDULED_TASK_NEXT_RUN_AT_COLUMN,
                SCHEDULED_TASK_CLAIM_OWNER_ID_COLUMN,
                SCHEDULED_TASK_CLAIM_EXPIRES_AT_COLUMN,
                SCHEDULED_TASK_LAST_CLAIMED_AT_COLUMN,
                SCHEDULED_TASK_LAST_FINISHED_AT_COLUMN,
                SCHEDULED_TASK_CREATED_AT_COLUMN,
                SCHEDULED_TASK_UPDATED_AT_COLUMN,
            ],
            &[SCHEDULED_TASK_ID_COLUMN],
        )
        .unique_keys(&[&[SCHEDULED_TASK_NAMESPACE_COLUMN, SCHEDULED_TASK_NAME_COLUMN]]),
    }
}

/// The legacy scheduled task catalog moved into `aster_forge_scheduled_tasks` under reverse-DNS
/// namespaces. Built by [`import`].
#[derive(Clone, Debug)]
pub struct ScheduledTaskImport {
    renames: Vec<NamespaceRename>,
    copy: LegacyImport,
}

/// Why [`ScheduledTaskImport::run`] refused or failed. The rename checks every legacy row before
/// it changes one; see [`ScheduledTaskImport::run`] for what a failure leaves behind.
#[derive(Debug, thiserror::Error)]
pub enum ScheduledTaskImportError {
    /// The renames are ambiguous: `legacy` is listed twice, or is also the target of a rename
    /// (so a renamed row could not be told from one still to rename).
    #[error("namespace rename {legacy} is listed twice or is also a rename target")]
    AmbiguousRename {
        /// The legacy namespace.
        legacy: &'static str,
    },
    /// The target namespace of `legacy` is longer than the legacy `namespace` column holds (64
    /// bytes), where the rename writes it before the copy.
    #[error("the namespace that {legacy} is renamed to is longer than 64 bytes")]
    RenameTooLong {
        /// The legacy namespace.
        legacy: &'static str,
    },
    /// Legacy rows are in namespaces no rename maps. Nothing was changed.
    #[error("legacy scheduled tasks are in namespaces no rename maps: {namespaces:?}")]
    UnmappedNamespaces {
        /// The unmapped legacy namespaces, sorted.
        namespaces: Vec<String>,
    },
    /// A legacy task name is not a valid [`ScheduledTaskName`]. Nothing was changed.
    #[error("a legacy scheduled task has an invalid name")]
    InvalidTaskName {
        /// The legacy row's id, to find the row (not in `Display`).
        task_id: String,
        /// The rule the name breaks.
        #[source]
        error: ScheduledTaskNameError,
    },
    /// Several legacy rows map to the same key. They are reported, never merged; nothing was
    /// changed.
    #[error("legacy scheduled tasks collide after the namespace renames: {collisions:?}")]
    Collisions {
        /// Each colliding key, sorted by id.
        collisions: Vec<LegacyKeyCollision>,
    },
    /// The copy into the Forge table refused or failed (after the rename committed).
    #[error("copying the renamed legacy scheduled tasks failed")]
    Copy(#[from] LegacyImportError),
    /// Reading or renaming the legacy rows failed. The driver's text stays in the source.
    #[error("renaming the legacy scheduled task namespaces failed")]
    Database(#[from] DbError),
}

impl From<DbErr> for ScheduledTaskImportError {
    fn from(error: DbErr) -> Self {
        Self::Database(DbError::from(error))
    }
}

impl From<ScheduledTaskImportError> for DbErr {
    fn from(error: ScheduledTaskImportError) -> Self {
        match error {
            ScheduledTaskImportError::Copy(error) => error.into(),
            ScheduledTaskImportError::Database(error) => Self::Migration(format!(
                "renaming the legacy scheduled task namespaces failed: {error}"
            )),
            other @ (ScheduledTaskImportError::AmbiguousRename { .. }
            | ScheduledTaskImportError::RenameTooLong { .. }
            | ScheduledTaskImportError::UnmappedNamespaces { .. }
            | ScheduledTaskImportError::InvalidTaskName { .. }
            | ScheduledTaskImportError::Collisions { .. }) => Self::Migration(other.to_string()),
        }
    }
}

/// Legacy rows that one key would hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyKeyCollision {
    /// The key's id after the renames.
    pub task_id: String,
    /// The legacy ids of the rows mapping to it, sorted.
    pub legacy_task_ids: Vec<String>,
}

/// One legacy row as the rename reads it.
struct LegacyRow {
    task_id: String,
    namespace: String,
    task_name: String,
}

impl ScheduledTaskImport {
    /// Reads the legacy rows from `table` instead of `scheduled_tasks`.
    #[must_use]
    pub fn from_table(mut self, table: impl Into<String>) -> Self {
        self.copy = self.copy.from_table(table);
        self
    }

    /// The legacy table read.
    #[must_use]
    pub fn source(&self) -> &str {
        self.copy.source()
    }

    /// The `aster_forge_*` table written.
    #[must_use]
    pub const fn target(&self) -> &'static str {
        self.copy.target()
    }

    /// Renames the legacy namespaces, then copies the catalog and drops the legacy table.
    ///
    /// 1. The rename reads every legacy row and checks them all before it changes one: each
    ///    namespace is a rename's legacy namespace (or already its target, from an interrupted
    ///    earlier run), each name is a valid [`ScheduledTaskName`], and no two rows map to the
    ///    same key. A failed check reports every unmapped namespace or every collision and
    ///    changes nothing.
    /// 2. In one transaction it rewrites each row's `namespace` and `task_id` to the key's, in the
    ///    legacy table, and commits.
    /// 3. The copy ([`LegacyImport::run`]) moves the rows into `aster_forge_scheduled_tasks`,
    ///    refusing rows that collide with different rows already there, and drops the legacy
    ///    table.
    ///
    /// Idempotent: a rerun after an interruption between 2 and 3 finds the rows renamed and only
    /// copies; a rerun after it finished finds no legacy table.
    ///
    /// # Errors
    ///
    /// The [`ScheduledTaskImportError`] checks, the copy's [`LegacyImportError`] and
    /// [`ScheduledTaskImportError::Database`] for a failed statement.
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<LegacyImportOutcome, ScheduledTaskImportError> {
        self.check_renames()?;
        if manager.has_table(self.copy.source()).await? {
            self.rename(manager).await?;
        }
        Ok(self.copy.run(manager).await?)
    }

    fn check_renames(&self) -> Result<(), ScheduledTaskImportError> {
        for (index, rename) in self.renames.iter().enumerate() {
            let listed_twice = self
                .renames
                .iter()
                .take(index)
                .any(|earlier| earlier.legacy == rename.legacy);
            let is_a_target = self
                .renames
                .iter()
                .any(|other| other.namespace.as_str() == rename.legacy);
            if listed_twice || is_a_target {
                return Err(ScheduledTaskImportError::AmbiguousRename {
                    legacy: rename.legacy,
                });
            }
            if rename.namespace.as_str().len() > LEGACY_NAMESPACE_MAX_LEN {
                return Err(ScheduledTaskImportError::RenameTooLong {
                    legacy: rename.legacy,
                });
            }
        }
        Ok(())
    }

    /// The reverse-DNS namespace of a legacy row's namespace: its rename's target, or itself when
    /// it already is one (renamed by an interrupted earlier run).
    fn namespace_for(&self, legacy: &str) -> Option<ReverseDns> {
        self.renames.iter().find_map(|rename| {
            (rename.legacy == legacy || rename.namespace.as_str() == legacy)
                .then(|| rename.namespace.clone())
        })
    }

    async fn rename(&self, manager: &SchemaManager<'_>) -> Result<(), ScheduledTaskImportError> {
        let db = manager.get_connection();
        let source = Alias::new(self.copy.source());
        let rows = db
            .query_all(
                Query::select()
                    .columns([
                        Alias::new(SCHEDULED_TASK_ID_COLUMN),
                        Alias::new(SCHEDULED_TASK_NAMESPACE_COLUMN),
                        Alias::new(SCHEDULED_TASK_NAME_COLUMN),
                    ])
                    .from(source.clone()),
            )
            .await?
            .iter()
            .map(|row| {
                Ok(LegacyRow {
                    task_id: row.try_get_by_index(0)?,
                    namespace: row.try_get_by_index(1)?,
                    task_name: row.try_get_by_index(2)?,
                })
            })
            .collect::<Result<Vec<_>, DbErr>>()?;

        let mut unmapped = Vec::new();
        let mut by_key: BTreeMap<String, Vec<&LegacyRow>> = BTreeMap::new();
        for row in &rows {
            let Some(namespace) = self.namespace_for(&row.namespace) else {
                unmapped.push(row.namespace.clone());
                continue;
            };
            let name = ScheduledTaskName::parse(&row.task_name).map_err(|error| {
                ScheduledTaskImportError::InvalidTaskName {
                    task_id: row.task_id.clone(),
                    error,
                }
            })?;
            by_key
                .entry(ScheduledTaskKey::new(namespace, name).id())
                .or_default()
                .push(row);
        }
        if !unmapped.is_empty() {
            unmapped.sort();
            unmapped.dedup();
            return Err(ScheduledTaskImportError::UnmappedNamespaces {
                namespaces: unmapped,
            });
        }
        let collisions: Vec<LegacyKeyCollision> = by_key
            .iter()
            .filter(|(_, rows)| rows.len() > 1)
            .map(|(task_id, rows)| {
                let mut legacy_task_ids: Vec<String> =
                    rows.iter().map(|row| row.task_id.clone()).collect();
                legacy_task_ids.sort();
                LegacyKeyCollision {
                    task_id: task_id.clone(),
                    legacy_task_ids,
                }
            })
            .collect();
        if !collisions.is_empty() {
            return Err(ScheduledTaskImportError::Collisions { collisions });
        }

        let txn = transaction::begin_write(db).await?;
        for (task_id, rows) in &by_key {
            for row in rows {
                if row.task_id == *task_id {
                    continue;
                }
                let namespace = task_id
                    .split_once(':')
                    .map_or(task_id.as_str(), |(namespace, _)| namespace);
                #[expect(
                    clippy::disallowed_methods,
                    reason = "migration time, one writer: one legacy row by its task id per statement"
                )]
                txn.execute(
                    Query::update()
                        .table(source.clone())
                        .value(Alias::new(SCHEDULED_TASK_ID_COLUMN), task_id.as_str())
                        .value(Alias::new(SCHEDULED_TASK_NAMESPACE_COLUMN), namespace)
                        .and_where(
                            Expr::col(Alias::new(SCHEDULED_TASK_ID_COLUMN))
                                .eq(row.task_id.as_str()),
                        ),
                )
                .await?;
            }
        }
        transaction::commit(txn).await?;
        Ok(())
    }
}

fn scheduled_tasks_table() -> Alias {
    Alias::new(SCHEDULED_TASKS_TABLE)
}

fn scheduled_task_id() -> Alias {
    Alias::new(SCHEDULED_TASK_ID_COLUMN)
}

fn scheduled_task_namespace() -> Alias {
    Alias::new(SCHEDULED_TASK_NAMESPACE_COLUMN)
}

fn scheduled_task_name() -> Alias {
    Alias::new(SCHEDULED_TASK_NAME_COLUMN)
}

fn scheduled_task_display_name() -> Alias {
    Alias::new(SCHEDULED_TASK_DISPLAY_NAME_COLUMN)
}

fn scheduled_task_next_run_at() -> Alias {
    Alias::new(SCHEDULED_TASK_NEXT_RUN_AT_COLUMN)
}

fn scheduled_task_claim_owner_id() -> Alias {
    Alias::new(SCHEDULED_TASK_CLAIM_OWNER_ID_COLUMN)
}

fn scheduled_task_claim_expires_at() -> Alias {
    Alias::new(SCHEDULED_TASK_CLAIM_EXPIRES_AT_COLUMN)
}

fn scheduled_task_last_claimed_at() -> Alias {
    Alias::new(SCHEDULED_TASK_LAST_CLAIMED_AT_COLUMN)
}

fn scheduled_task_last_finished_at() -> Alias {
    Alias::new(SCHEDULED_TASK_LAST_FINISHED_AT_COLUMN)
}

fn scheduled_task_created_at() -> Alias {
    Alias::new(SCHEDULED_TASK_CREATED_AT_COLUMN)
}

fn scheduled_task_updated_at() -> Alias {
    Alias::new(SCHEDULED_TASK_UPDATED_AT_COLUMN)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
fn utc_datetime_column(backend: DatabaseBackend, column: Alias) -> ColumnDef {
    let mut definition = ColumnDef::new(column);
    match backend {
        DatabaseBackend::MySql => {
            definition.custom(Alias::new("datetime(6)"));
        }
        _ => {
            definition.timestamp_with_time_zone();
        }
    }
    definition
}
