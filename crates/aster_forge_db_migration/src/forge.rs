//! Forge-owned migrations for Forge's own infrastructure tables.
//!
//! Products append [`forge_migrations`] once to their `MigratorTrait` list.
//! Every later Forge schema change ships as a new entry in that list, so
//! upgrading Forge brings its migrations along and products never hand-write
//! a migration for a Forge-owned table again.
//!
//! `SeaORM` (`sea-orm-migration` 2.0) treats the history as a set: pending
//! migrations are the listed names missing from `seaql_migrations`, run in
//! list order; a recorded name missing from the list is a hard startup error;
//! only `PostgreSQL` wraps each migration in a transaction. The rules below
//! follow from that.
//!
//! Product rules:
//!
//! 1. `migrations.extend(forge_migrations())` is the **last** line of the
//!    product's migration list, forever; new product migrations go before it.
//! 2. Product migrations never depend on a Forge-owned table: no foreign key
//!    to it, no DDL on it, no data backfill into it. On a fresh database every
//!    product migration runs before any Forge entry, so such a dependency
//!    breaks fresh installs only. Forge-table changes ship only through Forge
//!    releases.
//! 3. Downgrading Forge across a release that added an entry is unsupported:
//!    the older list no longer names an applied migration.
//! 4. Run the Migrator under the cross-process migration lock and verify the
//!    Forge entries afterwards; [`run_product_migrations`] does both:
//!
//! ```ignore
//! use aster_forge_db_migration::{MigrationLockOptions, run_product_migrations};
//!
//! // `Migrator::migrations()` ends with `migrations.extend(forge_migrations())`.
//! run_product_migrations::<Migrator>(&db, &MigrationLockOptions::new("aster-drive")).await?;
//! ```
//!
//! Forge rules:
//!
//! - Names are `forge_m<date>_<seq>_<what>` and are persistent: they are
//!   recorded in every product's migration history, so an entry is never
//!   renamed, removed or reordered. New entries are only appended, at the end
//!   of their table's group (see [`forge_migrations`]).
//! - Every `up` is idempotent **at each step** and inspects the catalog first:
//!   `MySQL` and `SQLite` have no transactional DDL, so an entry that failed
//!   halfway runs again from the start. It is safe on a fresh database, on
//!   tables created by a product's own earlier migrations (under product
//!   migration names), and when run twice.
//! - Every entry works on `SQLite`, `PostgreSQL` and `MySQL`.
//! - Entries are **expand-only**, written to be safe for rolling deploys:
//!   during an upgrade the new instance migrates while old instances keep
//!   serving on the new schema. Rolling deploys are a *guarantee* only from
//!   Forge 1.0 on, and for a product only from its first stable release.
//!   Before that, a release may require upgrading all instances together, and
//!   its release notes say so. An entry may only add new tables, nullable columns or columns
//!   with a default, and indexes. Drops, renames, type narrowing and
//!   `NOT NULL` without a default follow expand/contract: release N adds the
//!   new shape and the code writes both shapes, products adopt it, and a
//!   later release removes the old shape in a new entry.
//! - Every release that appends an entry says so under **Migrations** in the
//!   changelog: rolling a binary back across an applied entry fails startup.
//! - [`verify_forge_migrations_applied`] is the startup check that every
//!   entry is registered and has run.

use std::collections::HashSet;

use aster_forge_db::runtime_lease::{
    FORGE_RUNTIME_LEASE_GENERATION_MIGRATION, FORGE_RUNTIME_LEASES_MIGRATION,
    RUNTIME_LEASE_GENERATION_COLUMN, RUNTIME_LEASES_TABLE, create_runtime_leases_table,
};
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseConnection};

use crate::coordination::{MigrationLockOptions, run_migrator_with_lock};

/// Forge's infrastructure-table migrations, in their fixed order.
///
/// Append the result once to the product's migration list, typically at the
/// end:
///
/// ```ignore
/// fn migrations() -> Vec<Box<dyn MigrationTrait>> {
///     let mut migrations: Vec<Box<dyn MigrationTrait>> = vec![
///         Box::new(m20260606_000001_foundation_schema::Migration),
///         // ... product migrations ...
///     ];
///     migrations.extend(aster_forge_db_migration::forge_migrations());
///     migrations
/// }
/// ```
///
/// The list is grouped by table. `runtime_leases` is always included; every
/// other Forge-owned table joins through its Cargo feature (`scheduled-task`,
/// `mail-outbox` or `mail-outbox-native-tls`, `audit-log`, `system-config`),
/// so a product only gets the tables it uses. Enabling a feature later adds
/// that group's entries as pending migrations. Disabling it after they ran is
/// not supported: the history then names migrations the Migrator no longer
/// lists, which `SeaORM` rejects.
///
/// Products that created a Forge table under their own migration name keep
/// that migration; the Forge entry then finds the table and only applies what
/// is missing.
#[must_use]
pub fn forge_migrations() -> Vec<Box<dyn MigrationTrait>> {
    // One group per Forge-owned table, in a fixed order. A new table appends
    // its group here (behind its feature); a schema change to a table appends
    // its entry at the end of that table's group.
    let groups: Vec<MigrationGroup> = vec![
        runtime_lease_migrations,
        #[cfg(feature = "scheduled-task")]
        tables::scheduled_task_migrations,
        #[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
        tables::mail_outbox_migrations,
        #[cfg(feature = "audit-log")]
        tables::audit_log_migrations,
        #[cfg(feature = "system-config")]
        tables::system_config_migrations,
    ];
    groups.into_iter().flat_map(|group| group()).collect()
}

/// Builds the entries of one Forge-owned table, in their fixed order.
type MigrationGroup = fn() -> Vec<Box<dyn MigrationTrait>>;

fn runtime_lease_migrations() -> Vec<Box<dyn MigrationTrait>> {
    vec![
        Box::new(RuntimeLeasesTable),
        Box::new(RuntimeLeaseGeneration),
    ]
}

/// Forge migrations a product Migrator has not registered or not applied.
///
/// Returned by [`verify_forge_migrations_applied`]. Names are listed in
/// [`forge_migrations`] order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ForgeMigrationsPending {
    /// Forge migrations missing from the product Migrator's list: the product
    /// does not append [`forge_migrations`], or appends an older copy of it.
    pub not_registered: Vec<String>,
    /// Registered Forge migrations the database history does not record yet:
    /// the product's migrations have not been run since the Forge upgrade.
    pub not_applied: Vec<String>,
}

/// Failure of [`verify_forge_migrations_applied`].
#[derive(Debug, thiserror::Error)]
pub enum ForgeMigrationsError {
    /// Some Forge migrations are not registered or not applied.
    #[error(
        "Forge migrations missing (not registered: {:?}; not applied: {:?})",
        .0.not_registered,
        .0.not_applied
    )]
    Pending(ForgeMigrationsPending),
    /// Reading the migration history failed, including a history that records
    /// migrations the Migrator does not list.
    #[error("failed to read the migration history: {0}")]
    History(#[source] DbErr),
    /// Running the Migrator (or taking its lock) failed in
    /// [`run_product_migrations`].
    #[error("failed to run the product migrations: {0}")]
    Migration(#[source] DbErr),
}

/// Runs the product Migrator `M` under the cross-process migration lock
/// ([`run_migrator_with_lock`]), then [`verify_forge_migrations_applied`].
///
/// The one startup call for products: concurrent instances serialize on the
/// lock instead of racing the same migrations, and a Migrator that does not
/// append [`forge_migrations`] fails here instead of deep inside a store.
///
/// # Errors
///
/// [`ForgeMigrationsError::Migration`] when the lock or a migration fails;
/// otherwise the errors of [`verify_forge_migrations_applied`].
pub async fn run_product_migrations<M>(
    db: &DatabaseConnection,
    options: &MigrationLockOptions,
) -> Result<(), ForgeMigrationsError>
where
    M: MigratorTrait + 'static,
{
    run_migrator_with_lock::<M>(db, options, None)
        .await
        .map_err(ForgeMigrationsError::Migration)?;
    verify_forge_migrations_applied::<M, _>(db).await
}

/// Checks at startup that every entry of [`forge_migrations`] is registered
/// in the product Migrator `M` and recorded as applied in its history table.
///
/// A Forge store would otherwise fail somewhere deep at runtime on a missing
/// table, column or index. The check is read-only (it never creates the
/// history table), so it also works for a connection without DDL rights.
///
/// It requires the Forge entry itself, not only the object it creates: a
/// product that created a Forge table under its own migration name still has
/// to run the Forge entry. That is cheap (the entry finds the table and adds
/// only what is missing), and it is the only way to know later Forge entries
/// for that table have a consistent starting point.
///
/// # Errors
///
/// [`ForgeMigrationsError::Pending`] lists the missing names;
/// [`ForgeMigrationsError::History`] reports a failed history read.
pub async fn verify_forge_migrations_applied<M, C>(db: &C) -> Result<(), ForgeMigrationsError>
where
    M: MigratorTrait,
    C: ConnectionTrait,
{
    let forge: Vec<String> = forge_migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    let registered: HashSet<String> = M::migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    let pending: HashSet<String> = M::get_pending_migrations_read_only(db)
        .await
        .map_err(ForgeMigrationsError::History)?
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    let mut missing = ForgeMigrationsPending::default();
    for name in forge {
        if !registered.contains(&name) {
            missing.not_registered.push(name);
        } else if pending.contains(&name) {
            missing.not_applied.push(name);
        }
    }
    if missing.not_registered.is_empty() && missing.not_applied.is_empty() {
        Ok(())
    } else {
        Err(ForgeMigrationsError::Pending(missing))
    }
}

/// Creates `runtime_leases` (original shape) when it does not exist yet.
///
/// `down` is a no-op: the table may have been created by a product migration
/// that still owns dropping it, and an empty lease table left behind after a
/// rollback is harmless; `up` finds it again.
struct RuntimeLeasesTable;

impl MigrationName for RuntimeLeasesTable {
    fn name(&self) -> &str {
        FORGE_RUNTIME_LEASES_MIGRATION
    }
}

#[async_trait]
impl MigrationTrait for RuntimeLeasesTable {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        ensure_runtime_leases_table(manager).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

/// Adds the `generation` fencing column when it is missing.
///
/// Existing rows get generation 0; the first acquisition after the upgrade
/// moves them to 1. A missing table is created first rather than skipped, so
/// the lease store never meets a half-migrated schema. `down` drops the column
/// again when present; generations restart from 0 if it is re-added, so roll
/// it back only together with the binaries that use it.
struct RuntimeLeaseGeneration;

impl MigrationName for RuntimeLeaseGeneration {
    fn name(&self) -> &str {
        FORGE_RUNTIME_LEASE_GENERATION_MIGRATION
    }
}

#[async_trait]
impl MigrationTrait for RuntimeLeaseGeneration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        ensure_runtime_leases_table(manager).await?;
        if manager
            .has_column(RUNTIME_LEASES_TABLE, RUNTIME_LEASE_GENERATION_COLUMN)
            .await?
        {
            return Ok(());
        }
        manager
            .alter_table(add_runtime_lease_generation_column())
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager.has_table(RUNTIME_LEASES_TABLE).await?
            || !manager
                .has_column(RUNTIME_LEASES_TABLE, RUNTIME_LEASE_GENERATION_COLUMN)
                .await?
        {
            return Ok(());
        }
        manager
            .alter_table(drop_runtime_lease_generation_column())
            .await
    }
}

async fn ensure_runtime_leases_table(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    if manager.has_table(RUNTIME_LEASES_TABLE).await? {
        return Ok(());
    }
    manager
        .create_table(create_runtime_leases_table(manager.get_database_backend()))
        .await
}

/// 64-bit `NOT NULL DEFAULT 0` (`bigint` on `PostgreSQL`/`MySQL`, `integer`
/// on `SQLite`).
fn add_runtime_lease_generation_column() -> TableAlterStatement {
    Table::alter()
        .table(Alias::new(RUNTIME_LEASES_TABLE))
        .add_column(
            ColumnDef::new(Alias::new(RUNTIME_LEASE_GENERATION_COLUMN))
                .big_integer()
                .not_null()
                .default(0),
        )
        .to_owned()
}

fn drop_runtime_lease_generation_column() -> TableAlterStatement {
    Table::alter()
        .table(Alias::new(RUNTIME_LEASES_TABLE))
        .drop_column(Alias::new(RUNTIME_LEASE_GENERATION_COLUMN))
        .to_owned()
}

/// Creates a Forge-owned table and each of its indexes that is missing.
///
/// The create-table entry of every Forge table except `runtime_leases`.
/// Products created these tables with the same Forge builders and index
/// names before the tables moved into [`forge_migrations`], so the entry
/// checks the table and every index by name and creates only what is
/// missing; rows are never touched. `down` is a no-op: the table may belong
/// to a product migration, and `up` finds it again.
#[cfg(any(
    feature = "audit-log",
    feature = "mail-outbox",
    feature = "mail-outbox-native-tls",
    feature = "scheduled-task",
    feature = "system-config",
))]
mod tables {
    use sea_orm_migration::sea_orm::DatabaseBackend;

    use super::{
        DbErr, IndexCreateStatement, MigrationName, MigrationTrait, SchemaManager,
        TableCreateStatement, async_trait,
    };

    pub(super) struct EnsureTable {
        name: &'static str,
        table: &'static str,
        create: fn(DatabaseBackend) -> TableCreateStatement,
        indexes: fn() -> Vec<(&'static str, IndexCreateStatement)>,
    }

    impl MigrationName for EnsureTable {
        fn name(&self) -> &str {
            self.name
        }
    }

    #[async_trait]
    impl MigrationTrait for EnsureTable {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            if !manager.has_table(self.table).await? {
                manager
                    .create_table((self.create)(manager.get_database_backend()))
                    .await?;
            }
            for (index_name, index) in (self.indexes)() {
                if !manager.has_index(self.table, index_name).await? {
                    manager.create_index(index).await?;
                }
            }
            Ok(())
        }

        async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
            Ok(())
        }
    }

    #[cfg(feature = "scheduled-task")]
    pub(super) fn scheduled_task_migrations() -> Vec<Box<dyn MigrationTrait>> {
        use aster_forge_db::scheduled_task::{
            FORGE_SCHEDULED_TASKS_MIGRATION, SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX,
            SCHEDULED_TASK_NEXT_RUN_INDEX, SCHEDULED_TASKS_TABLE,
            create_scheduled_tasks_namespace_name_unique_index,
            create_scheduled_tasks_next_run_index, create_scheduled_tasks_table,
        };
        vec![Box::new(EnsureTable {
            name: FORGE_SCHEDULED_TASKS_MIGRATION,
            table: SCHEDULED_TASKS_TABLE,
            create: create_scheduled_tasks_table,
            indexes: || {
                vec![
                    (
                        SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX,
                        create_scheduled_tasks_namespace_name_unique_index(),
                    ),
                    (
                        SCHEDULED_TASK_NEXT_RUN_INDEX,
                        create_scheduled_tasks_next_run_index(),
                    ),
                ]
            },
        })]
    }

    #[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
    pub(super) fn mail_outbox_migrations() -> Vec<Box<dyn MigrationTrait>> {
        use aster_forge_db::mail_outbox::{
            FORGE_MAIL_OUTBOX_MIGRATION, MAIL_OUTBOX_DUE_INDEX, MAIL_OUTBOX_PROCESSING_INDEX,
            MAIL_OUTBOX_SENT_AT_INDEX, MAIL_OUTBOX_TABLE, create_mail_outbox_due_index,
            create_mail_outbox_processing_index, create_mail_outbox_sent_at_index,
            create_mail_outbox_table,
        };
        vec![Box::new(EnsureTable {
            name: FORGE_MAIL_OUTBOX_MIGRATION,
            table: MAIL_OUTBOX_TABLE,
            create: create_mail_outbox_table,
            indexes: || {
                vec![
                    (MAIL_OUTBOX_DUE_INDEX, create_mail_outbox_due_index()),
                    (
                        MAIL_OUTBOX_PROCESSING_INDEX,
                        create_mail_outbox_processing_index(),
                    ),
                    (
                        MAIL_OUTBOX_SENT_AT_INDEX,
                        create_mail_outbox_sent_at_index(),
                    ),
                ]
            },
        })]
    }

    #[cfg(feature = "audit-log")]
    pub(super) fn audit_log_migrations() -> Vec<Box<dyn MigrationTrait>> {
        use aster_forge_db::audit_log::{
            AUDIT_LOG_ACTION_CREATED_ID_INDEX, AUDIT_LOG_ACTION_CREATED_USER_INDEX,
            AUDIT_LOG_ACTION_INDEX, AUDIT_LOG_CREATED_AT_INDEX, AUDIT_LOG_CREATED_ID_INDEX,
            AUDIT_LOG_ENTITY_TYPE_CREATED_ID_INDEX, AUDIT_LOG_USER_CREATED_ID_INDEX,
            AUDIT_LOG_USER_ID_INDEX, AUDIT_LOGS_TABLE, FORGE_AUDIT_LOGS_MIGRATION,
            create_audit_logs_action_created_id_index, create_audit_logs_action_created_user_index,
            create_audit_logs_action_index, create_audit_logs_created_at_index,
            create_audit_logs_created_id_index, create_audit_logs_entity_type_created_id_index,
            create_audit_logs_table, create_audit_logs_user_created_id_index,
            create_audit_logs_user_id_index,
        };
        vec![Box::new(EnsureTable {
            name: FORGE_AUDIT_LOGS_MIGRATION,
            table: AUDIT_LOGS_TABLE,
            create: create_audit_logs_table,
            indexes: || {
                vec![
                    (
                        AUDIT_LOG_CREATED_AT_INDEX,
                        create_audit_logs_created_at_index(),
                    ),
                    (AUDIT_LOG_ACTION_INDEX, create_audit_logs_action_index()),
                    (AUDIT_LOG_USER_ID_INDEX, create_audit_logs_user_id_index()),
                    (
                        AUDIT_LOG_ACTION_CREATED_USER_INDEX,
                        create_audit_logs_action_created_user_index(),
                    ),
                    (
                        AUDIT_LOG_CREATED_ID_INDEX,
                        create_audit_logs_created_id_index(),
                    ),
                    (
                        AUDIT_LOG_USER_CREATED_ID_INDEX,
                        create_audit_logs_user_created_id_index(),
                    ),
                    (
                        AUDIT_LOG_ACTION_CREATED_ID_INDEX,
                        create_audit_logs_action_created_id_index(),
                    ),
                    (
                        AUDIT_LOG_ENTITY_TYPE_CREATED_ID_INDEX,
                        create_audit_logs_entity_type_created_id_index(),
                    ),
                ]
            },
        })]
    }

    #[cfg(feature = "system-config")]
    pub(super) fn system_config_migrations() -> Vec<Box<dyn MigrationTrait>> {
        use aster_forge_db::system_config::{
            FORGE_SYSTEM_CONFIG_MIGRATION, SYSTEM_CONFIG_KEY_UNIQUE_INDEX, SYSTEM_CONFIG_TABLE,
            create_system_config_key_unique_index, create_system_config_table,
        };
        vec![Box::new(EnsureTable {
            name: FORGE_SYSTEM_CONFIG_MIGRATION,
            table: SYSTEM_CONFIG_TABLE,
            create: create_system_config_table,
            indexes: || {
                vec![(
                    SYSTEM_CONFIG_KEY_UNIQUE_INDEX,
                    create_system_config_key_unique_index(),
                )]
            },
        })]
    }
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::sea_orm::sea_query::{
        MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
    };

    use super::*;

    /// The names are recorded in product migration histories: changing,
    /// removing or reordering one breaks every deployed product.
    #[test]
    fn forge_migration_names_and_order_are_a_stable_contract() {
        let names: Vec<String> = forge_migrations()
            .iter()
            .map(|migration| migration.name().to_string())
            .collect();
        let mut expected = vec![
            "forge_m20261201_000001_runtime_leases",
            "forge_m20261201_000002_runtime_lease_generation",
        ];
        if cfg!(feature = "scheduled-task") {
            expected.push("forge_m20261202_000100_scheduled_tasks");
        }
        if cfg!(any(
            feature = "mail-outbox",
            feature = "mail-outbox-native-tls"
        )) {
            expected.push("forge_m20261202_000101_mail_outbox");
        }
        if cfg!(feature = "audit-log") {
            expected.push("forge_m20261202_000102_audit_logs");
        }
        if cfg!(feature = "system-config") {
            expected.push("forge_m20261202_000103_system_config");
        }
        assert_eq!(names, expected);
    }

    #[test]
    fn generation_column_statements_are_portable() {
        let add = add_runtime_lease_generation_column();
        assert_eq!(
            add.to_string(SqliteQueryBuilder),
            "ALTER TABLE \"runtime_leases\" ADD COLUMN \"generation\" integer NOT NULL DEFAULT 0"
        );
        assert_eq!(
            add.to_string(PostgresQueryBuilder),
            "ALTER TABLE \"runtime_leases\" ADD COLUMN \"generation\" bigint NOT NULL DEFAULT 0"
        );
        assert_eq!(
            add.to_string(MysqlQueryBuilder),
            "ALTER TABLE `runtime_leases` ADD COLUMN `generation` bigint NOT NULL DEFAULT 0"
        );
        assert_eq!(
            drop_runtime_lease_generation_column().to_string(MysqlQueryBuilder),
            "ALTER TABLE `runtime_leases` DROP COLUMN `generation`"
        );
    }
}
