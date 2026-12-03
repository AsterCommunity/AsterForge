//! Forge's own migrations, in their own history, run before the product's.
//!
//! Each domain contributes a [`ForgeMigrationSet`] named by its reverse-DNS domain (RFC 0001):
//! its entries and the tables it declares. Products collect the sets they use in
//! [`ForgeMigrations`] and call [`run_product_migrations`], the one startup call. Under the
//! cross-process migration lock it runs the Forge entries first, recorded as `<domain>/<entry>`
//! in their own history table [`FORGE_MIGRATION_TABLE`] (`aster_forge_migrations`, separate from
//! the product's `seaql_migrations`), then the product's Migrator, then verifies the history.
//! After the run committed and the lock is released, it verifies every declared table and column
//! on the pool (not protected by the lock), and only then returns the `ForgeReady` the stores are
//! built from. Product
//! migrations may rely on the Forge tables existing (through Forge's facades and the
//! [`crate::legacy`] import helpers only, never by writing to them directly). Until RFC 0001 moves
//! the tables, this crate provides one set per current table (`runtime_lease_migrations`, …).
//!
//! The Forge history is classified before anything runs (see [`inspect_forge_history`]):
//!
//! - **empty**: no Forge entry has run (a new database, or one created before the product adopted
//!   Forge's tables). Every entry runs.
//! - **current**: every recorded entry belongs to an extended set. The missing ones run.
//! - **unknown**: the history records entries no extended set contains: the database was
//!   migrated by a newer Forge, another release line, or with a domain this build does not
//!   extend. Nothing runs and [`ForgeMigrationsError::UnknownHistory`] says how to recover,
//!   instead of `SeaORM`'s bare "migration file is missing".
//!
//! Forge rules for its entries:
//!
//! - Every entry creates the final shape of one Forge-owned table and its indexes, idempotently
//!   at each step (`IF NOT EXISTS`, indexes checked by name): `MySQL` has no transactional DDL, so
//!   an entry interrupted halfway runs again from the start.
//! - Entry names are `m<date>_<seq>_<table>`, recorded as `<domain>/<entry>`, and are persistent
//!   once released: a later schema change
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
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use aster_forge_db::schema::{ForgeReady, ReverseDns, SchemaCheckError, TableSpec, verify};

use sea_orm_migration::MigratorTraitSelf;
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

/// History table of the Forge migrations, next to the product's `seaql_migrations`.
pub const FORGE_MIGRATION_TABLE: &str = "aster_forge_migrations";

/// Maximum length in bytes of an entry name, the part after `<domain>/`. With a domain of at
/// most 128 bytes the recorded name stays within the 255-byte `version` column.
pub const FORGE_ENTRY_NAME_MAX_LEN: usize = 126;

/// One domain's Forge migrations: its entries, named `<domain>/<entry>` in the Forge history, and
/// the tables (with every column) the domain declares, which are verified after the run.
///
/// A domain crate defines its domain constant once; its store (`ForgeStore::DOMAIN`) and its
/// migration set both refer to it. Entries never depend on another domain's tables (no
/// cross-domain foreign keys or DDL), so the order of sets does not matter.
///
/// ```ignore
/// pub fn migrations() -> ForgeMigrationSet {
///     ForgeMigrationSet::new(DOMAIN, vec![TableSpec::of::<entity::Entity>()])
///         .entry(m20261204_000001_audit_logs::Migration)
/// }
/// ```
pub struct ForgeMigrationSet {
    domain: ReverseDns,
    tables: Vec<TableSpec>,
    entries: Vec<Arc<dyn MigrationTrait>>,
}

impl ForgeMigrationSet {
    /// An empty set for `domain`, declaring `tables`.
    #[must_use]
    pub const fn new(domain: ReverseDns, tables: Vec<TableSpec>) -> Self {
        Self {
            domain,
            tables,
            entries: Vec::new(),
        }
    }

    /// Appends an entry; entries run in the order they were added. Its name (from
    /// `MigrationName`) is recorded as `<domain>/<name>`: it starts with a lowercase ASCII letter,
    /// contains only `[a-z0-9_]` and is at most [`FORGE_ENTRY_NAME_MAX_LEN`] bytes.
    #[must_use]
    pub fn entry<M: MigrationTrait + 'static>(mut self, migration: M) -> Self {
        self.entries.push(Arc::new(migration));
        self
    }

    /// The domain the set belongs to.
    #[must_use]
    pub const fn domain(&self) -> &ReverseDns {
        &self.domain
    }
}

/// The Forge migration sets a product runs, collected one domain at a time:
///
/// ```ignore
/// let forge = ForgeMigrations::new()
///     .extend(aster_forge_db_migration::runtime_lease_migrations())
///     .extend(aster_forge_db_migration::audit_log_migrations());
/// let ready = run_product_migrations::<Migrator>(&db, forge, &options).await?;
/// ```
///
/// `extend` only collects; nothing is appended to the product's own migration list. Extending
/// one domain twice is an error reported by [`run_product_migrations`] before any database
/// access.
#[derive(Default)]
#[must_use = "the migrations run in `run_product_migrations`"]
pub struct ForgeMigrations {
    sets: Vec<ForgeMigrationSet>,
}

impl ForgeMigrations {
    /// No set yet.
    pub const fn new() -> Self {
        Self { sets: Vec::new() }
    }

    /// Adds a domain's set.
    pub fn extend(mut self, set: ForgeMigrationSet) -> Self {
        self.sets.push(set);
        self
    }

    /// Checks the sets and orders them by domain, so the order of `extend` calls never changes
    /// what runs or in which order.
    fn plan(&self) -> Result<ForgePlan, ForgeMigrationsAssemblyError> {
        let mut sets: Vec<&ForgeMigrationSet> = self.sets.iter().collect();
        sets.sort_by(|left, right| left.domain.cmp(&right.domain));
        let mut entries: Vec<PlannedEntry> = Vec::new();
        let mut tables = Vec::new();
        for (index, set) in sets.iter().enumerate() {
            if index > 0 && sets[index - 1].domain == set.domain {
                return Err(ForgeMigrationsAssemblyError::DuplicateDomain(
                    set.domain.clone(),
                ));
            }
            for migration in &set.entries {
                let entry = migration.name();
                if !valid_entry_name(entry) {
                    return Err(ForgeMigrationsAssemblyError::InvalidEntryName {
                        domain: set.domain.clone(),
                        entry: entry.to_owned(),
                    });
                }
                let name = format!("{}/{entry}", set.domain);
                if entries.iter().any(|planned| planned.name == name) {
                    return Err(ForgeMigrationsAssemblyError::DuplicateEntry(name));
                }
                entries.push(PlannedEntry {
                    name,
                    migration: Arc::clone(migration),
                });
            }
            tables.extend(set.tables.iter().cloned());
        }
        Ok(ForgePlan { entries, tables })
    }
}

/// `[a-z][a-z0-9_]*`, at most [`FORGE_ENTRY_NAME_MAX_LEN`] bytes: no `/`, so `<domain>/<entry>`
/// splits one way only.
fn valid_entry_name(entry: &str) -> bool {
    entry.len() <= FORGE_ENTRY_NAME_MAX_LEN
        && entry
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_lowercase())
        && entry
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// The Forge migration sets are assembled wrong; nothing touched the database.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ForgeMigrationsAssemblyError {
    /// The same domain was extended twice.
    #[error("the Forge migration domain `{0}` is extended twice")]
    DuplicateDomain(ReverseDns),
    /// An entry name breaks the entry name rule.
    #[error(
        "Forge migration entry `{entry}` of domain `{domain}` must start with a lowercase ASCII \
         letter, contain only a-z, 0-9 and '_', and be at most 126 bytes"
    )]
    InvalidEntryName {
        /// The entry's domain.
        domain: ReverseDns,
        /// The entry's name.
        entry: String,
    },
    /// Two entries share one recorded name.
    #[error("the Forge migration entry `{0}` is declared twice")]
    DuplicateEntry(String),
}

/// The checked sets: every entry under its recorded name, in run order, and every declared table.
struct ForgePlan {
    entries: Vec<PlannedEntry>,
    tables: Vec<TableSpec>,
}

impl ForgePlan {
    fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.name.as_str())
    }
}

#[async_trait]
impl MigratorTraitSelf for ForgePlan {
    fn migrations(&self) -> Vec<Box<dyn MigrationTrait>> {
        self.entries
            .iter()
            .map(|entry| Box::new(entry.clone()) as Box<dyn MigrationTrait>)
            .collect()
    }

    fn migration_table_name(&self) -> DynIden {
        Alias::new(FORGE_MIGRATION_TABLE).into_iden()
    }
}

/// One entry under its recorded name `<domain>/<entry>`.
#[derive(Clone)]
struct PlannedEntry {
    name: String,
    migration: Arc<dyn MigrationTrait>,
}

impl MigrationName for PlannedEntry {
    fn name(&self) -> &str {
        &self.name
    }
}

#[async_trait]
impl MigrationTrait for PlannedEntry {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        self.migration.up(manager).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        self.migration.down(manager).await
    }

    fn use_transaction(&self) -> Option<bool> {
        self.migration.use_transaction()
    }
}

/// The state of the Forge migration history, see [`inspect_forge_history`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ForgeHistory {
    /// No Forge entry has run yet.
    Empty,
    /// Every recorded entry is known; `pending` lists the ones still to run, in run order.
    Current {
        /// Entries not recorded yet.
        pending: Vec<String>,
    },
}

/// Forge entries not applied yet, from [`verify_forge_migrations_applied`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ForgeMigrationsPending {
    /// Entries the history does not record yet, in run order.
    pub not_applied: Vec<String>,
}

/// Forge entries the history records but this build does not know.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UnknownForgeMigrations {
    /// The unknown recorded entries, sorted.
    pub unknown: Vec<String>,
}

/// Failure of [`run_product_migrations`], [`inspect_forge_history`] or
/// [`verify_forge_migrations_applied`]; each variant names the step that failed.
#[derive(Debug, thiserror::Error)]
pub enum ForgeMigrationsError {
    /// Assembling the migration sets failed; nothing touched the database.
    #[error("assembling the Forge migration sets failed: {0}")]
    Assembly(#[from] ForgeMigrationsAssemblyError),
    /// Inspecting the history found entries this build does not know. Nothing was migrated.
    #[error(
        "inspecting the Forge migration history ({FORGE_MIGRATION_TABLE}) found migrations this \
         build does not know: {:?}. The database was migrated by a newer Forge, another release \
         line, or with a domain this build does not extend; upgrade from a supported release \
         line, extend the missing domain, or restore a backup taken before",
        .0.unknown
    )]
    UnknownHistory(UnknownForgeMigrations),
    /// Verifying the history found Forge entries that have not run.
    #[error(
        "verifying the Forge migration history found migrations not applied: {:?}; run the \
         migrations through run_product_migrations",
        .0.not_applied
    )]
    Pending(ForgeMigrationsPending),
    /// Reading the Forge migration history failed.
    #[error("reading the Forge migration history failed: {0}")]
    History(#[source] DbErr),
    /// Taking or releasing the migration lock, or committing the migrations, failed.
    #[error("the migration lock or its transaction failed: {0}")]
    Lock(#[source] DbErr),
    /// Running the extended Forge entries failed. The whole run is rolled back only when it runs
    /// in one outer transaction (`SQLite`, and `PostgreSQL` unless
    /// `MigrationLockOptions::with_postgres_transaction(false)`); otherwise, and on `MySQL`,
    /// entries completed before the failure stay applied and recorded.
    #[error("running the Forge migrations failed: {0}")]
    ForgeEntries(#[source] DbErr),
    /// Running the product's own migrations failed. Rolled back as for
    /// [`Self::ForgeEntries`]: only inside one outer transaction.
    #[error("running the product migrations failed: {0}")]
    ProductMigrations(#[source] DbErr),
    /// Verifying the extended domains' tables found gaps, or could not read the catalog.
    #[error("verifying the Forge schema failed: {0}")]
    Schema(#[source] SchemaCheckError),
}

/// Classifies the Forge migration history against the entries of `forge`, without changing
/// anything (it never creates the history table, so it also works without DDL rights).
///
/// # Errors
///
/// [`ForgeMigrationsError::Assembly`] when the sets are assembled wrong;
/// [`ForgeMigrationsError::UnknownHistory`] when the history records entries `forge` does not
/// contain; [`ForgeMigrationsError::History`] when the history cannot be read.
pub async fn inspect_forge_history<C>(
    db: &C,
    forge: &ForgeMigrations,
) -> Result<ForgeHistory, ForgeMigrationsError>
where
    C: ConnectionTrait,
{
    classify(db, &forge.plan()?).await
}

async fn classify<C>(db: &C, plan: &ForgePlan) -> Result<ForgeHistory, ForgeMigrationsError>
where
    C: ConnectionTrait,
{
    let recorded = recorded_forge_migrations(db)
        .await
        .map_err(ForgeMigrationsError::History)?;
    if recorded.is_empty() {
        return Ok(ForgeHistory::Empty);
    }
    let known: HashSet<&str> = plan.names().collect();
    let mut unknown: Vec<String> = recorded
        .iter()
        .filter(|name| !known.contains(name.as_str()))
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
        pending: plan
            .names()
            .filter(|name| !recorded.contains(*name))
            .map(str::to_owned)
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

/// Steps of [`run_product_migrations`] that can fail with a bare `DbErr` inside the lock; the
/// error is attributed to the last step reached.
const STEP_LOCK: u8 = 0;
const STEP_FORGE_ENTRIES: u8 = 1;
const STEP_PRODUCT_MIGRATIONS: u8 = 2;
const STEP_FINISH: u8 = 3;

/// Migrates and verifies in one step, and returns the [`ForgeReady`] the stores are built from.
///
/// Under one cross-process migration lock ([`with_migration_lock`]):
///
/// 1. inspect the Forge history ([`ForgeMigrationsError::UnknownHistory`] stops here, before any
///    change);
/// 2. run the pending entries of `forge`, in domain order;
/// 3. run the product Migrator `M`;
/// 4. verify the Forge history ([`ForgeMigrationsError::Pending`]).
///
/// Then, after the run committed and the lock is released, it verifies every table and column
/// every extended domain declares, read-only, on `db` itself, reporting all gaps in one error
/// ([`ForgeMigrationsError::Schema`]). This check is not protected by the migration lock. A gap
/// here is a fail-fast startup error like any other (on `MySQL` the DDL has committed statement by
/// statement anyway). The returned proof is for `db`, the pool that was checked.
///
/// Products keep their existing lock namespace (and `PostgreSQL` key) in `options`. Concurrent instances
/// serialize on the lock. Each step logs through `tracing`. It never repairs or creates tables
/// outside migration entries and never touches the product's tables.
///
/// # Errors
///
/// [`ForgeMigrationsError::Assembly`] before any database access; otherwise the variant of the
/// step that failed.
pub async fn run_product_migrations<M>(
    db: &DatabaseConnection,
    forge: ForgeMigrations,
    options: &MigrationLockOptions,
) -> Result<ForgeReady, ForgeMigrationsError>
where
    M: MigratorTrait + 'static,
{
    let plan = forge.plan()?;
    tracing::info!(
        entries = plan.entries.len(),
        tables = plan.tables.len(),
        "forge migrations assembled"
    );
    let step = Arc::new(AtomicU8::new(STEP_LOCK));
    let reached = Arc::clone(&step);
    let result = with_migration_lock(db, options, move |executor| {
        Box::pin(async move {
            // A history from another release line stops here, before any change.
            let pending = match classify(&executor, &plan).await {
                Ok(ForgeHistory::Empty) => plan.entries.len(),
                Ok(ForgeHistory::Current { pending }) => pending.len(),
                Err(error) => return Ok(Err(error)),
            };
            tracing::info!(pending, "forge migration history inspected");
            reached.store(STEP_FORGE_ENTRIES, Ordering::Relaxed);
            plan.up(reborrow(&executor), None).await?;
            tracing::info!(applied = pending, "forge migrations applied");
            reached.store(STEP_PRODUCT_MIGRATIONS, Ordering::Relaxed);
            M::up(reborrow(&executor), None).await?;
            tracing::info!("product migrations applied");
            reached.store(STEP_FINISH, Ordering::Relaxed);
            // Still under the lock: the history check sees exactly the state these runs produced.
            if let Err(error) = verify_applied(&executor, &plan).await {
                return Ok(Err(error));
            }
            tracing::info!("forge migration history verified");
            Ok(Ok(plan.tables))
        })
    })
    .await;
    let tables = match result {
        Ok(Ok(tables)) => tables,
        Ok(Err(error)) => return Err(error),
        Err(error) => {
            return Err(match step.load(Ordering::Relaxed) {
                STEP_FORGE_ENTRIES => ForgeMigrationsError::ForgeEntries(error),
                STEP_PRODUCT_MIGRATIONS => ForgeMigrationsError::ProductMigrations(error),
                _ => ForgeMigrationsError::Lock(error),
            });
        }
    };
    // After the commit, on the pool the stores use: the proof is for the pool that was checked.
    let ready = verify(db, tables)
        .await
        .map_err(ForgeMigrationsError::Schema)?;
    tracing::info!(tables = ready.tables().len(), "forge schema verified");
    Ok(ready)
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

/// Checks that every entry of `forge` has run. Read-only, like [`inspect_forge_history`].
///
/// # Errors
///
/// [`ForgeMigrationsError::Pending`] lists the entries not applied; otherwise as for
/// [`inspect_forge_history`].
pub async fn verify_forge_migrations_applied<C>(
    db: &C,
    forge: &ForgeMigrations,
) -> Result<(), ForgeMigrationsError>
where
    C: ConnectionTrait,
{
    verify_applied(db, &forge.plan()?).await
}

async fn verify_applied<C>(db: &C, plan: &ForgePlan) -> Result<(), ForgeMigrationsError>
where
    C: ConnectionTrait,
{
    let not_applied = match classify(db, plan).await? {
        ForgeHistory::Empty => plan.names().map(str::to_owned).collect(),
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

/// Every table entry of this build (one group per table, behind its feature), for the
/// identifier checks.
#[cfg(test)]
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
    ]
}

/// The Forge migration set of `aster_forge_runtime_leases`.
/// TODO(RFC-0001): moves to `aster_forge_runtime`.
#[must_use]
pub fn runtime_lease_migrations() -> ForgeMigrationSet {
    ForgeMigrationSet::new(
        aster_forge_db::schema::runtime_leases::DOMAIN,
        vec![TableSpec::of::<aster_forge_db::runtime_lease::Entity>()],
    )
    .entry(CreateForgeTable(m20261202_000100_runtime_leases::ENTRY))
}

/// The Forge migration set of `aster_forge_scheduled_tasks`.
/// TODO(RFC-0001): moves to `aster_forge_tasks`.
#[cfg(feature = "scheduled-task")]
#[must_use]
pub fn scheduled_task_migrations() -> ForgeMigrationSet {
    ForgeMigrationSet::new(
        aster_forge_db::schema::scheduled_tasks::DOMAIN,
        vec![TableSpec::of::<aster_forge_db::scheduled_task::Entity>()],
    )
    .entry(CreateForgeTable(m20261202_000101_scheduled_tasks::ENTRY))
}

/// The Forge migration set of `aster_forge_mail_outbox`.
/// TODO(RFC-0001): moves to `aster_forge_mail`.
#[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
#[must_use]
pub fn mail_outbox_migrations() -> ForgeMigrationSet {
    ForgeMigrationSet::new(
        aster_forge_db::schema::mail_outbox::DOMAIN,
        vec![TableSpec::of::<aster_forge_db::mail_outbox::Entity>()],
    )
    .entry(CreateForgeTable(m20261202_000102_mail_outbox::ENTRY))
}

/// The Forge migration set of `aster_forge_audit_logs`.
/// TODO(RFC-0001): moves to `aster_forge_audit`.
#[cfg(feature = "audit-log")]
#[must_use]
pub fn audit_log_migrations() -> ForgeMigrationSet {
    ForgeMigrationSet::new(
        aster_forge_db::schema::audit_logs::DOMAIN,
        vec![TableSpec::of::<aster_forge_db::audit_log::Entity>()],
    )
    .entry(CreateForgeTable(m20261202_000103_audit_logs::ENTRY))
}

/// The Forge migration set of `aster_forge_system_config`.
/// TODO(RFC-0001): moves to `aster_forge_config`.
#[cfg(feature = "system-config")]
#[must_use]
pub fn system_config_migrations() -> ForgeMigrationSet {
    ForgeMigrationSet::new(
        aster_forge_db::schema::system_config::DOMAIN,
        vec![TableSpec::of::<aster_forge_db::system_config::Entity>()],
    )
    .entry(CreateForgeTable(m20261202_000104_system_config::ENTRY))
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

    /// Every set of this build, extended in reverse domain order.
    fn every_set() -> ForgeMigrations {
        let forge = ForgeMigrations::new();
        #[cfg(feature = "system-config")]
        let forge = forge.extend(system_config_migrations());
        #[cfg(feature = "audit-log")]
        let forge = forge.extend(audit_log_migrations());
        #[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
        let forge = forge.extend(mail_outbox_migrations());
        #[cfg(feature = "scheduled-task")]
        let forge = forge.extend(scheduled_task_migrations());
        forge.extend(runtime_lease_migrations())
    }

    fn names(forge: &ForgeMigrations) -> Vec<String> {
        forge
            .plan()
            .expect("assembled")
            .names()
            .map(str::to_owned)
            .collect()
    }

    /// The names are recorded in every product database's Forge history: changing, removing or
    /// reordering one breaks deployed products once released. They run in domain order whatever
    /// the order of `extend` calls.
    #[test]
    fn entry_names_and_order_are_a_stable_contract() {
        let mut expected = Vec::new();
        if cfg!(feature = "audit-log") {
            expected.push("com.astercosm.forge.audit/m20261202_000103_audit_logs");
        }
        if cfg!(feature = "system-config") {
            expected.push("com.astercosm.forge.config/m20261202_000104_system_config");
        }
        if cfg!(any(
            feature = "mail-outbox",
            feature = "mail-outbox-native-tls"
        )) {
            expected.push("com.astercosm.forge.mail/m20261202_000102_mail_outbox");
        }
        expected.push("com.astercosm.forge.runtime/m20261202_000100_runtime_leases");
        if cfg!(feature = "scheduled-task") {
            expected.push("com.astercosm.forge.tasks/m20261202_000101_scheduled_tasks");
        }
        assert_eq!(names(&every_set()), expected);
        let tables: Vec<&str> = every_set()
            .plan()
            .expect("assembled")
            .tables
            .iter()
            .map(TableSpec::table)
            .collect();
        assert_eq!(tables.len(), expected.len(), "one table per set");
        assert_eq!(
            ForgePlan {
                entries: Vec::new(),
                tables: Vec::new()
            }
            .migration_table_name()
            .to_string(),
            FORGE_MIGRATION_TABLE
        );
    }

    /// The domain constants the sets use are the ones the stores will share, all under
    /// `com.astercosm.forge`.
    #[test]
    fn every_set_is_named_by_its_tables_domain() {
        let forge = ReverseDns::new("com.astercosm.forge");
        let runtime = runtime_lease_migrations();
        assert_eq!(
            runtime.domain(),
            &aster_forge_db::schema::runtime_leases::DOMAIN
        );
        assert!(runtime.domain().is_within(&forge));
        #[cfg(feature = "scheduled-task")]
        assert_eq!(
            scheduled_task_migrations().domain(),
            &aster_forge_db::schema::scheduled_tasks::DOMAIN
        );
        #[cfg(any(feature = "mail-outbox", feature = "mail-outbox-native-tls"))]
        assert_eq!(
            mail_outbox_migrations().domain(),
            &aster_forge_db::schema::mail_outbox::DOMAIN
        );
        #[cfg(feature = "audit-log")]
        assert_eq!(
            audit_log_migrations().domain(),
            &aster_forge_db::schema::audit_logs::DOMAIN
        );
        #[cfg(feature = "system-config")]
        assert_eq!(
            system_config_migrations().domain(),
            &aster_forge_db::schema::system_config::DOMAIN
        );
    }

    struct Named(&'static str);

    impl MigrationName for Named {
        fn name(&self) -> &str {
            self.0
        }
    }

    #[async_trait]
    impl MigrationTrait for Named {
        async fn up(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
            Ok(())
        }
    }

    const ONE: ReverseDns = ReverseDns::new("com.example.one");
    const TWO: ReverseDns = ReverseDns::new("com.example.two");

    #[test]
    fn no_set_and_an_empty_set_plan_nothing() {
        assert_eq!(names(&ForgeMigrations::new()), Vec::<String>::new());
        let empty = ForgeMigrations::new().extend(ForgeMigrationSet::new(ONE, Vec::new()));
        assert_eq!(names(&empty), Vec::<String>::new());
        assert_eq!(empty.plan().expect("assembled").tables, []);
    }

    #[test]
    fn the_order_of_extends_across_domains_does_not_matter() {
        let one = || {
            ForgeMigrationSet::new(ONE, Vec::new())
                .entry(Named("m1"))
                .entry(Named("m2"))
        };
        let two = || ForgeMigrationSet::new(TWO, Vec::new()).entry(Named("m1"));
        let forward = names(&ForgeMigrations::new().extend(one()).extend(two()));
        let backward = names(&ForgeMigrations::new().extend(two()).extend(one()));
        assert_eq!(forward, backward);
        assert_eq!(
            forward,
            [
                "com.example.one/m1",
                "com.example.one/m2",
                "com.example.two/m1"
            ],
            "domain order, then entry order within a set"
        );
    }

    #[test]
    fn extending_a_domain_twice_is_an_error() {
        let error = ForgeMigrations::new()
            .extend(ForgeMigrationSet::new(ONE, Vec::new()))
            .extend(ForgeMigrationSet::new(TWO, Vec::new()))
            .extend(ForgeMigrationSet::new(ONE, Vec::new()).entry(Named("m1")))
            .plan()
            .err()
            .expect("one twice");
        assert_eq!(error, ForgeMigrationsAssemblyError::DuplicateDomain(ONE));
        assert_eq!(
            error.to_string(),
            "the Forge migration domain `com.example.one` is extended twice"
        );
    }

    /// Two entries of one set with one name would record one history row for two migrations.
    #[test]
    fn a_prefixed_name_collision_is_an_error() {
        let error = ForgeMigrations::new()
            .extend(
                ForgeMigrationSet::new(ONE, Vec::new())
                    .entry(Named("m1"))
                    .entry(Named("m1")),
            )
            .plan()
            .err()
            .expect("m1 twice");
        assert_eq!(
            error,
            ForgeMigrationsAssemblyError::DuplicateEntry("com.example.one/m1".to_owned())
        );
        // The same entry name under two domains is two names.
        let names = names(
            &ForgeMigrations::new()
                .extend(ForgeMigrationSet::new(ONE, Vec::new()).entry(Named("m1")))
                .extend(ForgeMigrationSet::new(TWO, Vec::new()).entry(Named("m1"))),
        );
        assert_eq!(names, ["com.example.one/m1", "com.example.two/m1"]);
    }

    #[test]
    fn entry_names_follow_the_entry_name_rule() {
        let at_limit: &'static str = "m".repeat(FORGE_ENTRY_NAME_MAX_LEN).leak();
        let over: &'static str = "m".repeat(FORGE_ENTRY_NAME_MAX_LEN + 1).leak();
        assert!(
            ForgeMigrations::new()
                .extend(ForgeMigrationSet::new(ONE, Vec::new()).entry(Named(at_limit)))
                .plan()
                .is_ok()
        );
        for entry in ["", "M1", "1m", "_m", "m-1", "m/1", "m 1", "m.1", over] {
            let error = ForgeMigrations::new()
                .extend(ForgeMigrationSet::new(ONE, Vec::new()).entry(Named(entry)))
                .plan()
                .err()
                .unwrap_or_else(|| panic!("{entry:?} accepted"));
            assert_eq!(
                error,
                ForgeMigrationsAssemblyError::InvalidEntryName {
                    domain: ONE,
                    entry: entry.to_owned()
                },
                "{entry:?}"
            );
        }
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
