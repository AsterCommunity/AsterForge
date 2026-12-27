//! Forge's own migrations, in their own history, run before the product's.

use std::collections::{BTreeSet, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ForgeReady, TableSpec, verify};
use aster_forge_db::{DriverError, DriverStage};
use aster_forge_logging::Instrument as _;
use aster_forge_utils::reverse_dns::ReverseDns;

use sea_orm_migration::MigratorTraitSelf;
use sea_orm_migration::async_trait::async_trait;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseExecutor, DynIden, Statement,
};

use crate::coordination::{MigrationLockError, MigrationLockOptions, with_migration_lock};

mod add_columns;
pub mod ddl;
mod error;
mod floor;
pub(crate) mod identifier;
mod preflight;
mod product_history;
pub(crate) mod product_steps;
pub(crate) mod requirements;
mod sqlite_step;

pub use add_columns::{AddForgeColumns, AddedColumn};
pub use error::{
    ForgeMigrationsError, ForgeMigrationsErrorKind, ForgeMigrationsPending, UnknownForgeMigrations,
};
pub use floor::UpgradeFloor;
pub use identifier::{ForgeForeignKey, ForgeIndex, ForgeTableName};
pub use preflight::{
    PendingProductMigrations, PreflightConnection, PreflightError, PreflightFuture,
    PreflightRefusal, ProductContext, ProductPreflight, RefusedCheck,
};
pub use product_history::{
    ProductHistory, ProductHistoryGap, UnanchoredProductHistory, UnknownProductMigrations,
    inspect_product_history,
};
use requirements::run_order;
pub use sqlite_step::{ForeignKeyEnforcement, ForeignKeyViolation, ForeignKeyViolations};

/// History table of the Forge migrations, next to the product's `seaql_migrations`.
pub const FORGE_MIGRATION_TABLE: &str = "aster_forge_migrations";

/// The history table follows the Forge table rules, checked at compile time.
const _: ForgeTableName = ForgeTableName::new(FORGE_MIGRATION_TABLE);

/// Maximum length in bytes of an entry name, the part after `<domain>/`. With a domain of at
/// most 128 bytes the recorded name stays within the 255-byte `version` column.
pub const FORGE_ENTRY_NAME_MAX_LEN: usize = 126;

/// One domain's Forge migrations: its entries, named `<domain>/<entry>` in the Forge history, and
/// the tables (with every column) the domain declares, which are verified after the run.
///
/// A domain crate defines its domain constant once; its store (`ForgeStore::DOMAIN`) and its
/// migration set both refer to it. Entries depend on another domain's tables (a foreign key, see
/// [`ForgeForeignKey`]) only when the set names that domain with [`Self::requires`].
///
/// ```ignore
/// pub fn migrations() -> ForgeMigrationSet {
///     ForgeMigrationSet::new(DOMAIN, AuditLogStore::tables())
///         .entry(m20261204_000001_audit_logs::ENTRY)
/// }
/// ```
pub struct ForgeMigrationSet {
    domain: ReverseDns,
    pub(crate) requires: BTreeSet<ReverseDns>,
    tables: Vec<TableSpec>,
    entries: Vec<Arc<dyn MigrationTrait>>,
}

impl ForgeMigrationSet {
    /// An empty set for `domain`, declaring `tables`.
    #[must_use]
    pub const fn new(domain: ReverseDns, tables: Vec<TableSpec>) -> Self {
        Self {
            domain,
            requires: BTreeSet::new(),
            tables,
            entries: Vec::new(),
        }
    }

    /// Declares that the entries reference tables of `domain`, whose entries then run first. A
    /// product that extends this set without `domain`'s is refused before any database access.
    ///
    /// Entries that already ran stay as they are: on a database migrated before the requirement
    /// was added, only the missing entries run, in the new order.
    #[must_use]
    pub fn requires(mut self, domain: ReverseDns) -> Self {
        self.requires.insert(domain);
        self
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

    /// The entries, in order (`testing`'s schema snapshots run them one by one).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn entries(&self) -> &[Arc<dyn MigrationTrait>] {
        &self.entries
    }

    /// The tables the set declares.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn tables(&self) -> &[TableSpec] {
        &self.tables
    }
}

/// The Forge migration sets a product runs, collected one domain at a time:
///
/// ```ignore
/// let forge = ForgeMigrations::new()
///     .extend(aster_forge_runtime::migrations())
///     .extend(aster_forge_audit::migrations());
/// let ready = run_product_migrations::<Migrator>(&db, forge, &options, clock.clone()).await?;
/// ```
///
/// `extend` only collects; nothing is appended to the product's own migration list. Extending
/// one domain twice is an error reported by [`run_product_migrations`] before any database
/// access.
#[derive(Default)]
#[must_use = "the migrations run in `run_product_migrations`"]
pub struct ForgeMigrations {
    pub(crate) sets: Vec<ForgeMigrationSet>,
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

    /// The tables the extended sets declare, in run order: domain by domain as
    /// [`run_product_migrations`] runs them (required domains first), each set's tables in the
    /// order it declares them. These are the tables the run verifies; the history table
    /// [`FORGE_MIGRATION_TABLE`] is not one of them.
    ///
    /// For tools that copy or inspect a product database and must include Forge's tables (a copy
    /// between backends, a backup check): take the list from the same sets the product migrates
    /// with, so a table a Forge release adds is in it without the tool changing. Nothing touches
    /// the database.
    ///
    /// # Errors
    ///
    /// [`ForgeMigrationsAssemblyError`] when the sets are assembled wrong, as
    /// [`run_product_migrations`] would report it.
    pub fn tables(&self) -> Result<Vec<&'static str>, ForgeMigrationsAssemblyError> {
        Ok(self.plan()?.tables.iter().map(TableSpec::table).collect())
    }

    /// Checks the sets and orders them by domain, required domains first, so the order of
    /// `extend` calls never changes what runs or in which order.
    fn plan(&self) -> Result<ForgePlan, ForgeMigrationsAssemblyError> {
        let mut entries: Vec<PlannedEntry> = Vec::new();
        let mut tables = Vec::new();
        for set in run_order(&self.sets)? {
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
                    return Err(ForgeMigrationsAssemblyError::DuplicateEntry {
                        domain: set.domain.clone(),
                        entry: entry.to_owned(),
                    });
                }
                entries.push(PlannedEntry {
                    name,
                    domain: set.domain.clone(),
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
    /// A set requires a domain that is not extended.
    #[error(
        "the Forge migration domain `{domain}` requires `{required}`, which is not extended; \
         extend its migrations too"
    )]
    MissingRequiredDomain {
        /// The domain whose set has the requirement.
        domain: ReverseDns,
        /// The domain that is not extended.
        required: ReverseDns,
    },
    /// Domains require each other in a circle: each one requires the next, the last the first (a
    /// single one requires itself).
    #[error(
        "Forge migration domains require each other in a circle ({}); remove one `requires`",
        requirements::circle(.0)
    )]
    RequirementCycle(Vec<ReverseDns>),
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
    /// One domain declares the same entry twice (one recorded name `<domain>/<entry>`).
    #[error("the Forge migration entry `{entry}` of domain `{domain}` is declared twice")]
    DuplicateEntry {
        /// The entry's domain.
        domain: ReverseDns,
        /// The entry's name, which passed the entry name rule.
        entry: String,
    },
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
    domain: ReverseDns,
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
        let span = aster_forge_logging::span!(
            DEBUG,
            "forge_migration",
            migration = self.migration.name(),
            domain = %self.domain
        );
        self.migration.up(manager).instrument(span).await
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
    let recorded = recorded_versions(db, FORGE_MIGRATION_TABLE)
        .await
        .map_err(|error| {
            ForgeMigrationsError::History(DriverError::new(DriverStage::Operation, error))
        })?;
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

/// Whether `table` exists in the schema migrations create tables in (`current_schema()` on
/// `PostgreSQL`, the current database on `MySQL`, `main` on `SQLite`). Read-only.
async fn table_exists<C>(db: &C, table: &str) -> Result<bool, DbErr>
where
    C: ConnectionTrait,
{
    let backend = db.get_database_backend();
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
    )]
    let exists_sql = match backend {
        // In `current_schema()`, where `CREATE TABLE` puts the table and sea-orm-migration's own
        // probes look, not along `search_path`: a history table in a later schema of the path
        // (another role's `public`) is not this one. Once the table exists there, the unqualified
        // reads and sea-orm-migration's writes resolve to it: only `pg_catalog` and `pg_temp`
        // precede `current_schema()` in name resolution.
        DatabaseBackend::Postgres => {
            "SELECT CAST(COUNT(*) AS BIGINT) FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname = $1::text"
        }
        DatabaseBackend::MySql => {
            "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.tables \
             WHERE table_schema = DATABASE() AND table_name = ?"
        }
        _ => "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
    };
    let exists = db
        .query_one_raw(statement(backend, exists_sql, vec![table.into()]))
        .await?
        .map(|row| row.try_get_by_index::<i64>(0))
        .transpose()?
        .unwrap_or(0);
    Ok(exists != 0)
}

/// The versions recorded in the migration history `table`; empty when the table does not exist
/// ([`table_exists`]).
async fn recorded_versions<C>(db: &C, table: &str) -> Result<Vec<String>, DbErr>
where
    C: ConnectionTrait,
{
    if !table_exists(db, table).await? {
        return Ok(Vec::new());
    }
    let backend = db.get_database_backend();
    let select = Query::select()
        .column(Alias::new("version"))
        .from(Alias::new(table))
        .to_owned();
    db.query_all_raw(backend.build(&select))
        .await?
        .iter()
        .map(|row| row.try_get_by_index::<String>(0))
        .collect()
}

/// Steps of [`run_product_migrations`] whose `DbErr` the lock reports as
/// [`MigrationLockError::Migration`]; the error is attributed to the last step reached.
const STEP_LOCK: u8 = 0;
const STEP_PREFLIGHT: u8 = 1;
const STEP_FORGE_ENTRIES: u8 = 2;
const STEP_PRODUCT_MIGRATIONS: u8 = 3;
const STEP_FOREIGN_KEY_CHECK: u8 = 4;
const STEP_FINISH: u8 = 5;

/// Migrates and verifies in one step, and returns the [`ForgeReady`] the stores are built from,
/// carrying `clock`, the process's [`Clock`] (#445): build it once at startup over the process's
/// one time source and keep a clone for the product's own reads.
///
/// Under one cross-process migration lock ([`with_migration_lock`]):
///
/// 1. classify the product history as [`inspect_product_history`] does: an empty history over an
///    existing installation ([`MigrationLockOptions::with_existing_install_markers`]), one
///    below the upgrade floor ([`MigrationLockOptions::with_upgrade_floor`]), one with versions
///    the product does not know, or one with a gap stops here, before any change (on `MySQL`
///    the Forge entries' DDL would otherwise already be committed);
/// 2. inspect the Forge history ([`ForgeMigrationsError::UnknownHistory`] stops here, before any
///    change);
/// 3. when the run applies product migrations, call the product's preflight
///    ([`MigrationLockOptions::with_preflight`]) with them, read-only: a refusal stops here,
///    before any change ([`ForgeMigrationsError::PreflightRefused`]);
/// 4. run the pending entries of `forge`, in domain order, required domains first;
/// 5. run the product Migrator `M`;
/// 6. on `SQLite`, when product migrations ran, run `PRAGMA foreign_key_check`: any violation
///    rolls the whole run back ([`ForgeMigrationsError::ForeignKeyViolations`]);
/// 7. verify the Forge history ([`ForgeMigrationsError::UnrecordedAfterRun`]).
///
/// On `SQLite` the run is `SQLite`-safe for table rebuilds: `db` must be a pool of exactly one
/// connection ([`ForgeMigrationsError::SqliteWriterPool`], refused before the connection is
/// touched), foreign keys are turned off on it before the lock's transaction begins (`SQLite`
/// ignores the pragma inside one), and the connection's own setting is restored afterwards on
/// every path. The transaction checks its own connection first: one the pool opened in the
/// meantime (the old one expired or broke) still enforces foreign keys, and the run stops there,
/// before any change ([`ForgeMigrationsError::SqliteForeignKeyState`]).
///
/// Then, after the run committed and the lock is released, it verifies every table and column
/// every extended domain declares, read-only, on `db` itself, reporting all gaps in one error
/// ([`ForgeMigrationsError::Schema`]). This check is not protected by the migration lock. A gap
/// here is a fail-fast startup error like any other (on `MySQL` the DDL has committed statement by
/// statement anyway). The returned proof is for `db`, the pool that was checked.
///
/// Products keep their existing lock namespace (and `PostgreSQL` key) in `options`. Concurrent instances
/// serialize on the lock. Each step logs through `aster_forge_logging`. It never repairs or creates
/// tables outside migration entries and never touches the product's tables.
///
/// Each domain contributes a [`ForgeMigrationSet`] named by its reverse-DNS domain (RFC 0001):
/// its entries and the tables it declares. Products collect the sets they use in
/// [`ForgeMigrations`] and call [`run_product_migrations`], the one startup call. Under the
/// cross-process migration lock it runs the Forge entries first, recorded as `<domain>/<entry>`
/// in their own history table [`FORGE_MIGRATION_TABLE`] (`aster_forge_migrations`, separate from
/// the product's `seaql_migrations`), then the product's Migrator, then verifies the history.
/// After the run committed and the lock is released, it verifies every declared table and column
/// on the pool (not protected by the lock), and only then returns the `ForgeReady` the stores are
/// built from. Product
/// migrations may rely on the Forge tables existing (through Forge's facades and the
/// [`crate::legacy`] import helpers only, never by writing to them directly). Each domain crate
/// defines its own set (`aster_forge_audit::migrations()`, `aster_forge_runtime::migrations()`,
/// `aster_forge_config::system::migrations()`, RFC 0001); this crate owns no table.
///
/// The Forge history is classified before anything runs (see [`inspect_forge_history`]):
///
/// - **empty**: no Forge entry has run (a new database, or one created before the product adopted
///   Forge's tables). Every entry runs.
/// - **current**: every recorded entry belongs to an extended set. The missing ones run.
/// - **unknown**: the history records entries no extended set contains: the database was
///   migrated by a newer Forge, another release line, or with a domain this build does not
///   extend. Nothing runs and [`ForgeMigrationsError::UnknownHistory`] says how to recover,
///   instead of `SeaORM`'s bare "migration file is missing".
///
/// Forge rules for its entries:
///
/// - Every entry creates the final shape of one Forge-owned table and its indexes, idempotently
///   at each step (`IF NOT EXISTS`, indexes checked by name): `MySQL` has no transactional DDL, so
///   an entry interrupted halfway runs again from the start.
/// - Entry names are `m<date>_<seq>_<table>`, recorded as `<domain>/<entry>`, and are persistent
///   once released: a later schema change
///   of a table appends a new entry to that table's group; entries are never renamed, removed or
///   reordered. The sequence counts per domain, from `000001` (the domain prefix keeps names of
///   different domains apart); the sets still held here keep their `0001xx` numbers until they
///   move. Columns added to an existing table before a release records it fold into its create
///   entry.
/// - Entries are expand-only, written to be safe for rolling deploys: new tables, nullable
///   columns or columns with a default, and indexes. Rolling deploys are a *guarantee* only from
///   Forge 1.0 on, and for a product only from its first stable release; before that a release may
///   require upgrading all instances together, and its release notes say so. Drops, renames, narrowing and `NOT NULL` without a default go
///   through expand/contract over two releases.
/// - Every entry works on `SQLite`, `PostgreSQL` and `MySQL`, and every identifier it creates fits
///   `PostgreSQL`'s 63-byte limit (and so `MySQL`'s 64).
/// - Every release that appends an entry lists it under **Migrations** in the changelog.
/// - Forge squashes this list at 1.0 the same way products squash theirs: one baseline entry,
///   with older histories refused as unknown.
///
/// # Errors
///
/// [`ForgeMigrationsError::Assembly`] and [`ForgeMigrationsError::UnknownUpgradeFloor`] before
/// any database access; otherwise the variant of the step that failed.
pub async fn run_product_migrations<M>(
    db: &DatabaseConnection,
    forge: ForgeMigrations,
    options: &MigrationLockOptions,
    clock: Clock,
) -> Result<ForgeReady, ForgeMigrationsError>
where
    M: MigratorTrait + 'static,
{
    migrate::<M>(db, forge, options, product_steps::ProductSteps::All, clock).await
}

/// [`run_product_migrations`], applying the product migrations `product` selects: all of them, or
/// those up to a named one (`testing::run_product_migrations_until`).
pub(crate) async fn migrate<M>(
    db: &DatabaseConnection,
    forge: ForgeMigrations,
    options: &MigrationLockOptions,
    product: product_steps::ProductSteps,
    clock: Clock,
) -> Result<ForgeReady, ForgeMigrationsError>
where
    M: MigratorTrait + 'static,
{
    let span = aster_forge_logging::span!(
        INFO,
        "migrations",
        backend = aster_forge_db::backend_name(db.get_database_backend()),
        namespace = options.namespace()
    );
    // Boxed once, behind a trait object: the run nests deep into sqlx, and the compiler counts
    // every level of a caller's future against its depth limit (128). A product's startup future
    // ends here instead (#486). The run happens once per process, so the allocation is nothing.
    let run: Pin<Box<dyn Future<Output = Result<ForgeReady, ForgeMigrationsError>> + Send + '_>> =
        Box::pin(migrate_in_span::<M>(db, forge, options, product, clock));
    run.instrument(span).await
}

/// [`migrate`], inside its span.
async fn migrate_in_span<M>(
    db: &DatabaseConnection,
    forge: ForgeMigrations,
    options: &MigrationLockOptions,
    product: product_steps::ProductSteps,
    clock: Clock,
) -> Result<ForgeReady, ForgeMigrationsError>
where
    M: MigratorTrait + 'static,
{
    let plan = forge.plan()?;
    aster_forge_logging::debug!(
        domains = forge.sets.len(),
        entries = plan.entries.len(),
        tables = plan.tables.len(),
        "forge migrations assembled"
    );
    let policy = product_history::ProductPolicy::of::<M>(options)?;
    let foreign_keys_off = if db.get_database_backend() == DatabaseBackend::Sqlite {
        Some(sqlite_step::ForeignKeysOff::begin(db).await?)
    } else {
        None
    };
    let result = preflight::scoped(
        options.product_context().clone(),
        run_locked::<M>(db, plan, options, product, policy),
    )
    .await;
    let tables = match foreign_keys_off {
        Some(off) => off.restore(db, result).await?,
        None => result?,
    };
    // After the commit, on the pool the stores use: the proof is for the pool that was checked.
    // `verify` logs the result in its `schema_verify` span.
    verify(db, tables, clock)
        .await
        .map_err(ForgeMigrationsError::Schema)
}

/// The migrations under the lock; returns the declared tables to verify after the commit.
async fn run_locked<M>(
    db: &DatabaseConnection,
    plan: ForgePlan,
    options: &MigrationLockOptions,
    product: product_steps::ProductSteps,
    policy: product_history::ProductPolicy,
) -> Result<Vec<TableSpec>, ForgeMigrationsError>
where
    M: MigratorTrait + 'static,
{
    let sqlite = db.get_database_backend() == DatabaseBackend::Sqlite;
    let step = Arc::new(AtomicU8::new(STEP_LOCK));
    let reached = Arc::clone(&step);
    let violations = Arc::new(OnceLock::new());
    let found = Arc::clone(&violations);
    // Cloned into the callback: the `for<'a>` callback cannot borrow the options.
    let context = options.product_context().clone();
    let result = with_migration_lock(db, options, move |executor| {
        Box::pin(async move {
            // The connection the run holds must not enforce foreign keys (`SQLite`).
            if sqlite && let Err(error) = sqlite_step::ensure_off(&executor).await {
                return Ok(Err(error));
            }
            // A product history this build does not continue (an existing installation without
            // history, older than the floor, unknown versions, a gap) stops here, before any
            // change: on `MySQL` the Forge entries' DDL would already be committed.
            let product_history = match product_history::classify::<M, _>(&executor, policy).await {
                Ok(product_history) => product_history,
                Err(error) => return Ok(Err(error)),
            };
            // A history from another release line stops here, before any change.
            let (history, pending) = match classify(&executor, &plan).await {
                Ok(ForgeHistory::Empty) => ("empty", plan.entries.len()),
                Ok(ForgeHistory::Current { pending }) => ("current", pending.len()),
                Err(error) => return Ok(Err(error)),
            };
            aster_forge_logging::debug!(history, pending, "forge migration history inspected");
            let (steps, applies) = product.select(product_history.pending());
            // The product's refusals, before any change: on `MySQL` the Forge entries' DDL would
            // already be committed. A run that applies no product migration has nothing to refuse.
            if let Err(refused) =
                run_preflight(policy.preflight, &context, &reached, &executor, applies).await?
            {
                return Ok(Err(refused));
            }
            reached.store(STEP_FORGE_ENTRIES, Ordering::Relaxed);
            plan.up(reborrow(&executor), None)
                .instrument(aster_forge_logging::span!(
                    INFO,
                    "migrator",
                    migrator = "forge",
                    pending
                ))
                .await?;
            if pending > 0 {
                aster_forge_logging::info!(applied = pending, "forge migrations applied");
            } else {
                aster_forge_logging::debug!(applied = pending, "forge migrations applied");
            }
            reached.store(STEP_PRODUCT_MIGRATIONS, Ordering::Relaxed);
            let pending = applies.len();
            #[expect(
                clippy::disallowed_methods,
                reason = "the product migration step of the entry point that the lint redirects to"
            )]
            M::up(reborrow(&executor), steps)
                .instrument(aster_forge_logging::span!(
                    INFO,
                    "migrator",
                    migrator = "product",
                    pending
                ))
                .await?;
            // sea-orm-migration logs each applied product migration at INFO itself.
            aster_forge_logging::debug!(applied = pending, "product migrations applied");
            // Before the commit, so a violation rolls the whole run back. Only when product
            // migrations ran: an unrelated violation does not block a start that changes nothing.
            if sqlite && pending > 0 {
                reached.store(STEP_FOREIGN_KEY_CHECK, Ordering::Relaxed);
                let rows = sqlite_step::foreign_key_violations(&executor).await?;
                if !rows.is_empty() {
                    let count = rows.len();
                    // Set once: this callback runs once.
                    found.get_or_init(|| ForeignKeyViolations { violations: rows });
                    return Err(DbErr::Custom(format!(
                        "{count} SQLite foreign-key violation(s) after the product migrations"
                    )));
                }
                aster_forge_logging::debug!("sqlite foreign keys checked");
            }
            reached.store(STEP_FINISH, Ordering::Relaxed);
            // Still under the lock: the history check sees exactly the state these runs produced.
            // After this run, an entry missing from the history is a failed run.
            match not_applied(&executor, &plan).await {
                Err(error) => return Ok(Err(error)),
                Ok(not_applied) if !not_applied.is_empty() => {
                    return Ok(Err(ForgeMigrationsError::UnrecordedAfterRun(
                        ForgeMigrationsPending { not_applied },
                    )));
                }
                Ok(_) => {}
            }
            aster_forge_logging::debug!("forge migration history verified");
            Ok(Ok(plan.tables))
        })
    })
    .await;
    match result {
        Ok(result) => result,
        Err(MigrationLockError::Migration(error)) => Err(match step.load(Ordering::Relaxed) {
            STEP_PREFLIGHT => ForgeMigrationsError::Preflight(error),
            STEP_FORGE_ENTRIES => ForgeMigrationsError::ForgeEntries(error),
            STEP_PRODUCT_MIGRATIONS => ForgeMigrationsError::ProductMigrations(error),
            STEP_FOREIGN_KEY_CHECK => match violations.get() {
                Some(violations) => ForgeMigrationsError::ForeignKeyViolations(violations.clone()),
                None => ForgeMigrationsError::SqliteForeignKeys(error),
            },
            _ => ForgeMigrationsError::Lock(MigrationLockError::Migration(error)),
        }),
        Err(error) => Err(ForgeMigrationsError::Lock(error)),
    }
}

/// Calls the product's preflight, if it declared one, with the migrations the run applies and the
/// product's context; a run that applies none has nothing to refuse and does not call it.
/// `Ok(Err(..))` when it refused or a check does not fit the database
/// (`PreflightError::Unfit`), `Err` when one of its statements failed.
async fn run_preflight(
    preflight: Option<ProductPreflight>,
    context: &ProductContext,
    reached: &AtomicU8,
    executor: &DatabaseExecutor<'_>,
    applies: &[String],
) -> Result<Result<(), ForgeMigrationsError>, DbErr> {
    let Some(preflight) = preflight else {
        return Ok(Ok(()));
    };
    if applies.is_empty() {
        return Ok(Ok(()));
    }
    reached.store(STEP_PREFLIGHT, Ordering::Relaxed);
    let applies = PendingProductMigrations::new(applies.to_vec());
    match preflight(
        PreflightConnection::in_run(reborrow(executor)),
        &applies,
        context,
    )
    .await
    {
        Ok(()) => {
            aster_forge_logging::debug!("product preflight passed");
            Ok(Ok(()))
        }
        Err(PreflightError::Refused(refusal)) => {
            Ok(Err(ForgeMigrationsError::PreflightRefused(refusal)))
        }
        Err(PreflightError::Unfit(error)) => Ok(Err(ForgeMigrationsError::PreflightUnfit(error))),
        Err(PreflightError::Database(error)) => Err(error),
    }
}

/// The same connection or transaction, borrowed again, so one lock callback can run two
/// migrators.
pub(crate) fn reborrow<'a>(executor: &'a DatabaseExecutor<'_>) -> DatabaseExecutor<'a> {
    match executor {
        DatabaseExecutor::Connection(connection) => DatabaseExecutor::Connection(connection),
        DatabaseExecutor::Transaction(transaction) => DatabaseExecutor::Transaction(transaction),
        DatabaseExecutor::OwnedTransaction(transaction) => {
            DatabaseExecutor::Transaction(transaction)
        }
    }
}

/// The entries of `plan` the history does not record yet, in run order.
async fn not_applied<C>(db: &C, plan: &ForgePlan) -> Result<Vec<String>, ForgeMigrationsError>
where
    C: ConnectionTrait,
{
    Ok(match classify(db, plan).await? {
        ForgeHistory::Empty => plan.names().map(str::to_owned).collect(),
        ForgeHistory::Current { pending } => pending,
    })
}

/// A Forge entry that creates one table and its named indexes, idempotently at each step, from
/// the frozen DDL in the entry's own module. A domain crate keeps one constant per entry and adds
/// it to its set with [`ForgeMigrationSet::entry`]:
///
/// ```ignore
/// pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
///     "m20261204_000001_audit_logs",
///     ForgeTableName::new(names::TABLE),
///     create,
///     &[ForgeIndex::new(names::CREATED_AT_INDEX, &[names::CREATED_AT])],
/// );
/// ```
///
/// The table and index names are checked as the entry constant is evaluated, at compile time
/// ([`ForgeTableName`], [`ForgeIndex`]). `create` must be `IF NOT EXISTS`; an index is created
/// only when no index of its name exists (`MySQL` has no `CREATE INDEX IF NOT EXISTS`), so a rerun
/// after an interrupted first run completes the entry.
#[derive(Clone, Copy)]
pub struct CreateForgeTable {
    name: &'static str,
    table: ForgeTableName,
    create: fn(DatabaseBackend) -> TableCreateStatement,
    indexes: &'static [ForgeIndex],
    foreign_keys: &'static [ForgeForeignKey],
}

impl CreateForgeTable {
    /// The entry `name` (persistent once released), creating `table` with `create` and then
    /// `indexes`, in order.
    #[must_use]
    pub const fn new(
        name: &'static str,
        table: ForgeTableName,
        create: fn(DatabaseBackend) -> TableCreateStatement,
        indexes: &'static [ForgeIndex],
    ) -> Self {
        Self {
            name,
            table,
            create,
            indexes,
            foreign_keys: &[],
        }
    }

    /// The same entry with `foreign_keys` in its `CREATE TABLE`. Name the domain of a parent
    /// table in another one with [`ForgeMigrationSet::requires`]; the schema snapshot test fails
    /// without it.
    #[must_use]
    pub const fn foreign_keys(self, foreign_keys: &'static [ForgeForeignKey]) -> Self {
        Self {
            foreign_keys,
            ..self
        }
    }

    /// The table the entry creates.
    #[must_use]
    pub const fn table(&self) -> &'static str {
        self.table.as_str()
    }

    /// The table's create statement for `backend`, with its foreign keys.
    #[must_use]
    pub fn create_statement(&self, backend: DatabaseBackend) -> TableCreateStatement {
        let mut statement = (self.create)(backend);
        for key in self.foreign_keys {
            statement.foreign_key(&mut key.statement(self.table()));
        }
        statement
    }

    /// The table's indexes, in the order they are created.
    #[must_use]
    pub const fn indexes(&self) -> &'static [ForgeIndex] {
        self.indexes
    }

    /// The `CREATE INDEX` statement for `index` on the entry's table (`IF NOT EXISTS` where the
    /// backend has it).
    #[must_use]
    pub fn index_statement(&self, index: &ForgeIndex) -> IndexCreateStatement {
        index.statement(self.table)
    }
}

impl MigrationName for CreateForgeTable {
    fn name(&self) -> &str {
        self.name
    }
}

#[async_trait]
impl MigrationTrait for CreateForgeTable {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(self.create_statement(manager.get_database_backend()))
            .await?;
        // `MySQL` has no `CREATE INDEX IF NOT EXISTS`: check each index by name, so a rerun after
        // an interrupted first run completes it.
        for index in self.indexes {
            if manager.has_index(self.table(), index.name()).await? {
                aster_forge_logging::debug!(
                    table = self.table(),
                    index = index.name(),
                    "index already present"
                );
            } else {
                manager.create_index(self.index_statement(index)).await?;
            }
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(self.table()))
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
mod raw_column_canary;
#[cfg(test)]
mod tests;
