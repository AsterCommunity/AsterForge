//! Forge's own migrations, in their own history, run before the product's.
//!
//! Forge owns its infrastructure tables (`aster_forge_*`). [`ForgeMigrator`] creates them and
//! records its entries in its own history table, [`FORGE_MIGRATION_TABLE`]
//! (`aster_forge_migrations`), separate from the product's `seaql_migrations`. Products never
//! register Forge entries in their own list. [`run_product_migrations`] is the one startup call:
//! under the cross-process migration lock it runs [`ForgeMigrator`] first, then the product's
//! Migrator, so product migrations may rely on the Forge tables existing (through Forge's facades
//! and the [`crate::legacy`] import helpers only, never by writing to them directly).
//!
//! The Forge history is classified before anything runs (see [`inspect_forge_history`]):
//!
//! - **empty**: no Forge entry has run (a new database, or one created before the product adopted
//!   Forge's tables). Every entry runs.
//! - **current**: every recorded entry is one this release knows. The missing ones run.
//! - **unknown**: the history records entries this release does not know: the database was
//!   migrated by a newer Forge, or by another release line. Nothing runs and
//!   [`ForgeMigrationsError::UnknownHistory`] says how to recover (upgrade from a supported
//!   release line, or restore a backup), instead of `SeaORM`'s bare "migration file is missing".
//!
//! Forge rules for its entries:
//!
//! - Every entry creates the final shape of one Forge-owned table and its indexes, idempotently
//!   at each step (`IF NOT EXISTS`, indexes checked by name): `MySQL` has no transactional DDL, so
//!   an entry interrupted halfway runs again from the start.
//! - Names are `m<date>_<seq>_<table>` and are persistent once released: a later schema change
//!   of a table appends a new entry to that table's group; entries are never renamed, removed or
//!   reordered. Sequence ranges: `000100`-`000199` the core tables below, `000200`-`000299`
//!   account verification and external authentication. Columns added to an existing table
//!   before a release records it fold into its create entry.
//! - Entries are expand-only, written to be safe for rolling deploys: new tables, nullable
//!   columns or columns with a default, and indexes. Rolling deploys are a *guarantee* only from
//!   Forge 1.0 on, and for a product only from its first stable release; before that a release may
//!   require upgrading all instances together, and its release notes say so. Drops, renames, narrowing and `NOT NULL` without a default go
//!   through expand/contract over two releases.
//! - Every entry works on `SQLite`, `PostgreSQL` and `MySQL`, and every identifier it creates fits
//!   `PostgreSQL`'s 63-byte limit (and so `MySQL`'s 64).
//! - Every release that appends an entry lists it under **Migrations** in the changelog.
//! - Forge squashes this list at 1.0 the same way products squash theirs: one baseline entry,
//!   with older histories refused as unknown.

use std::collections::HashSet;

use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseExecutor, DynIden, Statement,
};

use crate::coordination::{MigrationLockOptions, with_migration_lock};

mod ddl;
mod m20261202_000100_runtime_leases;
#[cfg(feature = "scheduled-task")]
mod m20261202_000101_scheduled_tasks;
#[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
mod m20261202_000102_mail_outbox;
#[cfg(feature = "audit-log")]
mod m20261202_000103_audit_logs;
#[cfg(feature = "system-config")]
mod m20261202_000104_system_config;
#[cfg(feature = "verification")]
mod m20261202_000200_verification_tokens;
#[cfg(feature = "verification")]
mod m20261202_000201_verification_cooldowns;
#[cfg(feature = "external-auth-flows")]
mod m20261202_000202_external_auth_login_flows;
#[cfg(feature = "external-auth-flows")]
mod m20261202_000203_external_auth_pending_flows;
#[cfg(feature = "external-auth-flows")]
mod m20261202_000204_external_auth_identities;

/// History table of the Forge migrations, next to the product's `seaql_migrations`.
pub const FORGE_MIGRATION_TABLE: &str = "aster_forge_migrations";

/// The migrator of Forge's own tables, with its own history ([`FORGE_MIGRATION_TABLE`]).
///
/// The list is grouped by table. `aster_forge_runtime_leases` is always included; every other
/// table joins through its Cargo feature (`scheduled-task`, `mail-outbox` or
/// `mail-outbox-native-tls`, `audit-log`, `system-config`, `verification`,
/// `external-auth-flows`), so a product only gets the tables it
/// uses. Enabling a feature later adds that group's entries as pending. Disabling it after they
/// ran is refused at startup: the history then records entries this build does not know.
///
/// Products run it through [`run_product_migrations`], never on its own: that keeps Forge first
/// and both under one lock.
pub struct ForgeMigrator;

#[async_trait]
impl MigratorTrait for ForgeMigrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        forge_tables()
            .into_iter()
            .map(|schema| Box::new(CreateForgeTable(schema)) as Box<dyn MigrationTrait>)
            .collect()
    }

    fn migration_table_name() -> DynIden {
        Alias::new(FORGE_MIGRATION_TABLE).into_iden()
    }
}

/// The Forge entries of this build, in order (one group per table, behind its feature). A new
/// table appends its group here; a change to a table appends its entry to that table's group.
pub(crate) fn forge_tables() -> Vec<ForgeTableEntry> {
    vec![
        m20261202_000100_runtime_leases::ENTRY,
        #[cfg(feature = "scheduled-task")]
        m20261202_000101_scheduled_tasks::ENTRY,
        #[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
        m20261202_000102_mail_outbox::ENTRY,
        #[cfg(feature = "audit-log")]
        m20261202_000103_audit_logs::ENTRY,
        #[cfg(feature = "system-config")]
        m20261202_000104_system_config::ENTRY,
        #[cfg(feature = "verification")]
        m20261202_000200_verification_tokens::ENTRY,
        #[cfg(feature = "verification")]
        m20261202_000201_verification_cooldowns::ENTRY,
        #[cfg(feature = "external-auth-flows")]
        m20261202_000202_external_auth_login_flows::ENTRY,
        #[cfg(feature = "external-auth-flows")]
        m20261202_000203_external_auth_pending_flows::ENTRY,
        #[cfg(feature = "external-auth-flows")]
        m20261202_000204_external_auth_identities::ENTRY,
    ]
}

/// A Forge entry that creates one table: its frozen DDL, kept in the entry's own module, with the
/// names from `aster_forge_db::schema`.
#[derive(Clone, Copy)]
pub(crate) struct ForgeTableEntry {
    /// The entry's persistent name.
    pub(crate) name: &'static str,
    /// The table it creates.
    pub(crate) table: &'static str,
    /// The table's create statement (`IF NOT EXISTS`).
    pub(crate) create: fn(sea_orm_migration::sea_orm::DatabaseBackend) -> TableCreateStatement,
    /// The table's indexes, each with its name.
    pub(crate) indexes: fn() -> Vec<(&'static str, IndexCreateStatement)>,
}

/// The migration of one [`ForgeTableEntry`].
struct CreateForgeTable(ForgeTableEntry);

impl MigrationName for CreateForgeTable {
    fn name(&self) -> &str {
        self.0.name
    }
}

#[async_trait]
impl MigrationTrait for CreateForgeTable {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table((self.0.create)(manager.get_database_backend()))
            .await?;
        // `MySQL` has no `CREATE INDEX IF NOT EXISTS`: check each index by name, so a rerun after
        // an interrupted first run completes it.
        for (name, index) in (self.0.indexes)() {
            if !manager.has_index(self.0.table, name).await? {
                manager.create_index(index).await?;
            }
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(self.0.table))
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

/// The state of the Forge migration history, see [`inspect_forge_history`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ForgeHistory {
    /// No Forge entry has run yet.
    Empty,
    /// Every recorded entry is known; `pending` lists the ones still to run, in list order.
    Current {
        /// Entries not recorded yet.
        pending: Vec<String>,
    },
}

/// Forge entries this release has not applied yet, from [`verify_forge_migrations_applied`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ForgeMigrationsPending {
    /// Entries of [`ForgeMigrator`] the history does not record yet, in list order.
    pub not_applied: Vec<String>,
}

/// Forge entries the history records but this release does not know.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UnknownForgeMigrations {
    /// The unknown recorded entries, sorted.
    pub unknown: Vec<String>,
}

/// Failure of [`run_product_migrations`], [`inspect_forge_history`] or
/// [`verify_forge_migrations_applied`].
#[derive(Debug, thiserror::Error)]
pub enum ForgeMigrationsError {
    /// The Forge history records entries this release does not know. Nothing was migrated.
    #[error(
        "the Forge migration history ({FORGE_MIGRATION_TABLE}) records migrations this release \
         does not know: {:?}. The database was migrated by a newer Forge or another release line; \
         upgrade from a supported release line, or restore a backup taken before",
        .0.unknown
    )]
    UnknownHistory(UnknownForgeMigrations),
    /// Some Forge entries have not run.
    #[error(
        "Forge migrations not applied: {:?}; run the migrations through run_product_migrations",
        .0.not_applied
    )]
    Pending(ForgeMigrationsPending),
    /// Reading the Forge migration history failed.
    #[error("failed to read the Forge migration history: {0}")]
    History(#[source] DbErr),
    /// Taking the lock, or running the Forge or product migrations, failed.
    #[error("failed to run the migrations: {0}")]
    Migration(#[source] DbErr),
}

/// Classifies the Forge migration history without changing anything (it never creates the
/// history table, so it also works without DDL rights).
///
/// # Errors
///
/// [`ForgeMigrationsError::UnknownHistory`] when the history records entries this release does
/// not know; [`ForgeMigrationsError::History`] when the history cannot be read.
pub async fn inspect_forge_history<C>(db: &C) -> Result<ForgeHistory, ForgeMigrationsError>
where
    C: ConnectionTrait,
{
    let recorded = recorded_forge_migrations(db)
        .await
        .map_err(ForgeMigrationsError::History)?;
    if recorded.is_empty() {
        return Ok(ForgeHistory::Empty);
    }
    let known: Vec<String> = ForgeMigrator::migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect();
    let known_set: HashSet<&str> = known.iter().map(String::as_str).collect();
    let mut unknown: Vec<String> = recorded
        .iter()
        .filter(|name| !known_set.contains(name.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(ForgeMigrationsError::UnknownHistory(
            UnknownForgeMigrations { unknown },
        ));
    }
    let recorded: HashSet<String> = recorded.into_iter().collect();
    Ok(ForgeHistory::Current {
        pending: known
            .into_iter()
            .filter(|name| !recorded.contains(name))
            .collect(),
    })
}

/// The entry names recorded in [`FORGE_MIGRATION_TABLE`]; empty when the table does not exist.
async fn recorded_forge_migrations<C>(db: &C) -> Result<Vec<String>, DbErr>
where
    C: ConnectionTrait,
{
    let backend = db.get_database_backend();
    let exists_sql = match backend {
        DatabaseBackend::Postgres => {
            // Resolved along `search_path`, like the unqualified reads of the table.
            "SELECT CAST(CASE WHEN to_regclass($1::text) IS NULL THEN 0 ELSE 1 END AS BIGINT)"
        }
        DatabaseBackend::MySql => {
            "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.tables \
             WHERE table_schema = DATABASE() AND table_name = ?"
        }
        _ => "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
    };
    let exists = db
        .query_one_raw(statement(
            backend,
            exists_sql,
            vec![FORGE_MIGRATION_TABLE.into()],
        ))
        .await?
        .map(|row| row.try_get_by_index::<i64>(0))
        .transpose()?
        .unwrap_or(0);
    if exists == 0 {
        return Ok(Vec::new());
    }
    let select = Query::select()
        .column(Alias::new("version"))
        .from(Alias::new(FORGE_MIGRATION_TABLE))
        .to_owned();
    db.query_all_raw(backend.build(&select))
        .await?
        .iter()
        .map(|row| row.try_get_by_index::<String>(0))
        .collect()
}

/// Runs [`ForgeMigrator`], then the product Migrator `M`, then [`verify_forge_migrations_applied`],
/// all under one cross-process migration lock ([`with_migration_lock`]), so the check sees the
/// state the runs produced.
///
/// The one startup (and test) call for products. The Forge history is classified first: an
/// unknown history stops before anything runs. Concurrent instances serialize on the lock.
/// Products keep their existing lock namespace (and `PostgreSQL` key) in `options`.
///
/// # Errors
///
/// [`ForgeMigrationsError::UnknownHistory`] for a history from another release line;
/// [`ForgeMigrationsError::Migration`] when the lock or a migration fails; otherwise the errors
/// of [`verify_forge_migrations_applied`].
pub async fn run_product_migrations<M>(
    db: &DatabaseConnection,
    options: &MigrationLockOptions,
) -> Result<(), ForgeMigrationsError>
where
    M: MigratorTrait + 'static,
{
    with_migration_lock(db, options, |executor| {
        Box::pin(async move {
            // A history from another release line stops here, before any change.
            if let Err(error) = inspect_forge_history(&executor).await {
                return Ok(Err(error));
            }
            ForgeMigrator::up(reborrow(&executor), None).await?;
            M::up(reborrow(&executor), None).await?;
            // Still under the lock: the check sees exactly the state these runs produced.
            Ok(verify_forge_migrations_applied(&executor).await)
        })
    })
    .await
    .map_err(ForgeMigrationsError::Migration)?
}

/// The same connection or transaction, borrowed again, so one lock callback can run two
/// migrators.
fn reborrow<'a>(executor: &'a DatabaseExecutor<'_>) -> DatabaseExecutor<'a> {
    match executor {
        DatabaseExecutor::Connection(connection) => DatabaseExecutor::Connection(connection),
        DatabaseExecutor::Transaction(transaction) => DatabaseExecutor::Transaction(transaction),
        DatabaseExecutor::OwnedTransaction(transaction) => {
            DatabaseExecutor::Transaction(transaction)
        }
    }
}

/// Checks at startup that every [`ForgeMigrator`] entry of this build has run.
///
/// A Forge store would otherwise fail somewhere deep at runtime on a missing table, column or
/// index. Read-only, like [`inspect_forge_history`].
///
/// # Errors
///
/// [`ForgeMigrationsError::Pending`] lists the entries not applied;
/// [`ForgeMigrationsError::UnknownHistory`] and [`ForgeMigrationsError::History`] as for
/// [`inspect_forge_history`].
pub async fn verify_forge_migrations_applied<C>(db: &C) -> Result<(), ForgeMigrationsError>
where
    C: ConnectionTrait,
{
    let not_applied = match inspect_forge_history(db).await? {
        ForgeHistory::Empty => ForgeMigrator::migrations()
            .iter()
            .map(|migration| migration.name().to_owned())
            .collect(),
        ForgeHistory::Current { pending } => pending,
    };
    if not_applied.is_empty() {
        Ok(())
    } else {
        Err(ForgeMigrationsError::Pending(ForgeMigrationsPending {
            not_applied,
        }))
    }
}

/// A raw statement for `backend`, for catalog queries with bound values.
pub(crate) fn statement(
    backend: DatabaseBackend,
    sql: &str,
    values: Vec<sea_orm_migration::sea_orm::Value>,
) -> Statement {
    Statement::from_sql_and_values(backend, sql, values)
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::sea_orm::sea_query::{
        MysqlQueryBuilder, PostgresQueryBuilder, SqliteQueryBuilder,
    };

    use super::*;

    /// The names are recorded in every product database's Forge history: changing, removing or
    /// reordering one breaks deployed products once released.
    #[test]
    fn entry_names_and_order_are_a_stable_contract() {
        let names: Vec<String> = ForgeMigrator::migrations()
            .iter()
            .map(|migration| migration.name().to_owned())
            .collect();
        let mut expected = vec!["m20261202_000100_runtime_leases"];
        if cfg!(feature = "scheduled-task") {
            expected.push("m20261202_000101_scheduled_tasks");
        }
        if cfg!(any(
            feature = "mail-outbox",
            feature = "mail-outbox-native-tls"
        )) {
            expected.push("m20261202_000102_mail_outbox");
        }
        if cfg!(feature = "audit-log") {
            expected.push("m20261202_000103_audit_logs");
        }
        if cfg!(feature = "system-config") {
            expected.push("m20261202_000104_system_config");
        }
        if cfg!(feature = "verification") {
            expected.push("m20261202_000200_verification_tokens");
            expected.push("m20261202_000201_verification_cooldowns");
        }
        if cfg!(feature = "external-auth-flows") {
            expected.push("m20261202_000202_external_auth_login_flows");
            expected.push("m20261202_000203_external_auth_pending_flows");
            expected.push("m20261202_000204_external_auth_identities");
        }
        assert_eq!(names, expected);
        assert_eq!(
            ForgeMigrator::migration_table_name().to_string(),
            FORGE_MIGRATION_TABLE
        );
    }

    /// On `MySQL` the binary collation of key columns is part of the column type, before
    /// `NOT NULL` and `PRIMARY KEY` (anywhere else it is a syntax error).
    #[test]
    fn mysql_binary_keys_are_valid_column_definitions() {
        let leases = (m20261202_000100_runtime_leases::ENTRY.create)(DatabaseBackend::MySql)
            .to_string(MysqlQueryBuilder);
        assert!(
            leases.contains(
                "`lease_id` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL \
                 PRIMARY KEY"
            ),
            "{leases}"
        );
        let postgres = (m20261202_000100_runtime_leases::ENTRY.create)(DatabaseBackend::Postgres)
            .to_string(PostgresQueryBuilder);
        assert!(
            postgres.contains("\"lease_id\" varchar(191) NOT NULL PRIMARY KEY"),
            "{postgres}"
        );
    }

    /// Quoted identifiers of a rendered statement.
    fn identifiers(sql: &str) -> Vec<String> {
        let mut found = Vec::new();
        for quote in ['"', '`'] {
            let mut parts = sql.split(quote);
            parts.next();
            while let (Some(identifier), Some(_)) = (parts.next(), parts.next()) {
                found.push(identifier.to_owned());
            }
        }
        found
    }

    /// Every identifier Forge creates fits `PostgreSQL`'s 63-byte limit (and so `MySQL`'s 64):
    /// table, column and index names on every backend, and the names `PostgreSQL` derives itself
    /// (`<table>_pkey`, and `<table>_<column>_seq` for an auto-increment key). Names are chosen
    /// to fit; nothing may rely on truncation.
    #[test]
    fn every_forge_identifier_fits_the_postgres_limit() {
        const LIMIT: usize = 63;
        let mut checked = 0;
        for schema in forge_tables() {
            let mut names = vec![
                FORGE_MIGRATION_TABLE.to_owned(),
                format!("{FORGE_MIGRATION_TABLE}_pkey"),
                format!("{}_pkey", schema.table),
                format!("{}_id_seq", schema.table),
            ];
            for backend in [
                DatabaseBackend::Postgres,
                DatabaseBackend::MySql,
                DatabaseBackend::Sqlite,
            ] {
                let create = (schema.create)(backend);
                names.extend(identifiers(&create.to_string(PostgresQueryBuilder)));
                names.extend(identifiers(&create.to_string(MysqlQueryBuilder)));
                names.extend(identifiers(&create.to_string(SqliteQueryBuilder)));
            }
            for (name, index) in (schema.indexes)() {
                names.push(name.to_owned());
                names.extend(identifiers(&index.to_string(PostgresQueryBuilder)));
                names.extend(identifiers(&index.to_string(MysqlQueryBuilder)));
            }
            assert!(
                schema.table.starts_with("aster_forge_"),
                "{} has the Forge prefix",
                schema.table
            );
            for (name, _) in (schema.indexes)() {
                assert!(
                    name.starts_with("idx_aster_forge_"),
                    "{name} has the Forge prefix"
                );
            }
            for name in names {
                assert!(name.len() <= LIMIT, "{name} is {} bytes", name.len());
                checked += 1;
            }
        }
        assert!(checked > 0);
    }
}
