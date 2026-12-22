//! [`ForgeMigrationsError`], the failure of the migration runner and its read-only checks, and
//! the payloads its variants carry.

use aster_forge_db::DriverError;
use aster_forge_db::schema::SchemaCheckError;
use aster_forge_utils::error::OperatorDetail;

use super::{
    FORGE_MIGRATION_TABLE, ForeignKeyEnforcement, ForeignKeyViolations,
    ForgeMigrationsAssemblyError, PreflightRefusal, ProductHistoryGap, UnanchoredProductHistory,
    UnknownProductMigrations, UpgradeFloor,
};
use crate::coordination::MigrationLockError;

/// Forge entries a finished run left unrecorded ([`ForgeMigrationsError::UnrecordedAfterRun`]).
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

/// Failure of [`run_product_migrations`](super::run_product_migrations),
/// [`inspect_forge_history`](super::inspect_forge_history),
/// or [`inspect_product_history`](super::inspect_product_history); each variant
/// names the step that failed, and the cause is its typed source. A migration's own error (a failed statement, a product migration's
/// `DbErr`, a refused legacy import) is a [`DriverError`], which prints only its stage, codes and
/// kind: its `driver()` returns the raw error for an operator console, never for a log or a
/// client.
#[derive(Debug, thiserror::Error)]
pub enum ForgeMigrationsError {
    /// Assembling the migration sets failed; nothing touched the database.
    #[error("assembling the Forge migration sets failed")]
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
    /// [`run_product_migrations`](super::run_product_migrations) ran, but its final check under
    /// the lock found Forge entries the history does not record: an entry did not record itself.
    /// What the run applied is committed.
    #[error(
        "the migrations ran, but the Forge migration history does not record {:?}; check \
         {FORGE_MIGRATION_TABLE} before starting again",
        .0.not_applied
    )]
    UnrecordedAfterRun(ForgeMigrationsPending),
    /// Reading the Forge migration history failed.
    #[error("reading the Forge migration history failed")]
    History(#[source] DriverError),
    /// Taking or releasing the migration lock, beginning or committing the migration
    /// transaction failed; [`MigrationLockError::Timeout`] when another instance held the lock
    /// for the whole wait, and [`MigrationLockError::CommitOutcomeUnknown`] when a failed
    /// `COMMIT` may have applied the migration.
    #[error("the migration lock or its transaction failed")]
    Lock(#[source] MigrationLockError),
    /// The product's preflight
    /// ([`MigrationLockOptions::with_preflight`](crate::MigrationLockOptions::with_preflight))
    /// refused the upgrade: its data does not fit the pending migrations. Nothing was migrated
    /// or changed, on any backend. `Display` names each refusal without stored values; the rows
    /// to fix are listed in [`Self::operator_detail`]. The check's report says how to fix
    /// them: only the product knows with which tool.
    #[error(
        "the upgrade was refused before anything changed: {0}. The operator detail lists what to \
         fix; fix it, then start the upgrade again"
    )]
    PreflightRefused(PreflightRefusal),
    /// A statement of the product's preflight failed in the database
    /// ([`PreflightError::Database`](crate::PreflightError::Database)). A check that does not fit
    /// the database is [`Self::PreflightUnfit`]. Nothing was migrated.
    #[error("running the product's upgrade preflight failed")]
    Preflight(#[source] DriverError),
    /// A check of the product's preflight cannot run on this database as the product configured
    /// it ([`PreflightError::Unfit`](crate::PreflightError::Unfit)): the check's own error, a
    /// product bug or a schema the release does not expect. Nothing was migrated. The check's
    /// error writes no stored value, in `Display`, `Debug` or its source chain; a failed
    /// statement is [`Self::Preflight`], never in here.
    #[error("a check of the product's upgrade preflight does not fit this database")]
    PreflightUnfit(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// Running the extended Forge entries failed. The whole run is rolled back only when it runs
    /// in one outer transaction (`SQLite`, and `PostgreSQL` unless
    /// `MigrationLockOptions::without_postgres_transaction()`); otherwise, and on `MySQL`,
    /// entries completed before the failure stay applied and recorded.
    #[error("running the Forge migrations failed")]
    ForgeEntries(#[source] DriverError),
    /// Running the product's own migrations failed. Rolled back as for
    /// [`Self::ForgeEntries`]: only inside one outer transaction.
    #[error("running the product migrations failed")]
    ProductMigrations(#[source] DriverError),
    /// Verifying the extended domains' tables found gaps, or could not read the catalog.
    #[error("verifying the Forge schema failed")]
    Schema(#[source] SchemaCheckError),
    /// The upgrade floor names none of the product's migrations: a product constant out of step
    /// with its migration list. Refused before any database access.
    #[error(
        "the upgrade floor names {:?}, which is not one of the product's migrations",
        .0.migration()
    )]
    UnknownUpgradeFloor(UpgradeFloor),
    /// The product history is not empty and lacks the floor migration: the database was last
    /// migrated by a release older than the floor. Nothing was migrated.
    #[error(
        "the database was migrated by a release older than {release}, the oldest this release \
         upgrades from: upgrade to {release} and start it once, then upgrade to this release",
        release = .0.release()
    )]
    BelowUpgradeFloor(UpgradeFloor),
    /// Reading the product's migration history, or the catalog for its install markers,
    /// failed.
    #[error("reading the product migration history failed")]
    ProductHistory(#[source] DriverError),
    /// The product history is empty, but tables of an existing installation are present
    /// (`MigrationLockOptions::with_existing_install_markers`): its history was lost or never
    /// written, and the first migration would fail partway. Nothing was migrated.
    #[error(
        "the database has no product migration history but holds tables of an existing \
         installation ({:?}): restore its migration history or a backup, or use an empty \
         database",
        .0.markers
    )]
    UnanchoredProductHistory(UnanchoredProductHistory),
    /// The product history records versions the product's migrator does not know: a newer or
    /// another build migrated the database. Nothing was migrated.
    #[error(
        "the product migration history records migrations this build does not know: {:?}. A \
         newer or another build migrated the database; run that build, or restore a backup \
         taken before",
        .0.unknown
    )]
    UnknownProductHistory(UnknownProductMigrations),
    /// The product history lacks migrations that come before one it records: not a history any
    /// build of the product wrote. Nothing was migrated.
    #[error(
        "the product migration history lacks migrations before ones it records: {:?}; it is not \
         a history this product writes, so restore a backup taken before",
        .0.missing
    )]
    ProductHistoryGap(ProductHistoryGap),
    /// `SQLite` migrations need a writer pool of exactly one connection: the foreign-key pragma
    /// set before the run covers only the connection it ran on. `max_connections` is the pool's
    /// limit, `None` when the connection is not a native `SQLite` pool. Refused before the
    /// connection is touched.
    #[error("SQLite migrations need a writer pool of exactly one connection")]
    SqliteWriterPool {
        /// The pool's connection limit.
        max_connections: Option<u32>,
    },
    /// Reading or setting `SQLite`'s foreign-key pragma around the run, or running
    /// `PRAGMA foreign_key_check`, failed.
    #[error("reading, setting or checking SQLite foreign keys around the migrations failed")]
    SqliteForeignKeys(#[source] DriverError),
    /// `SQLite`'s foreign-key setting did not take the requested value: the connection still
    /// reports the other one.
    #[error(
        "the SQLite foreign-key setting stayed {} after requesting {requested}",
        .requested.other()
    )]
    SqliteForeignKeyState {
        /// The requested setting.
        requested: ForeignKeyEnforcement,
    },
    /// `PRAGMA foreign_key_check` found child rows without a parent after the product
    /// migrations: a table rebuild broke a reference, or the data already held one. The whole
    /// run (Forge entries and product migrations) was rolled back; the foreign-key setting was
    /// restored.
    #[error(
        "the SQLite foreign-key check after the product migrations found {} violation(s); the \
         run was rolled back",
        .0.violations.len()
    )]
    ForeignKeyViolations(ForeignKeyViolations),
}

/// What a [`ForgeMigrationsError`] means for the operator, from
/// [`ForgeMigrationsError::kind`]: the classification a product CLI (preflight, `doctor`,
/// `migrate`) and startup branch on, instead of listing the variants. Forge classifies every
/// variant in one exhaustive `match`, so a new variant does not compile until it is classified,
/// and products need no change.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ForgeMigrationsErrorKind {
    /// The database's migration history is not one this call may migrate or use: a newer or
    /// another build migrated it, it is below the upgrade floor, it has a gap, its history was
    /// lost over existing tables, or (for a runtime-only verification) migrations have not run.
    /// Nothing was changed, and `Display` says what the operator does next.
    RefusedHistory,
    /// The product's preflight refused the upgrade: rows the pending migrations cannot take
    /// (names that collide under a new unique key, values a new rule refuses). Nothing was
    /// changed. `Display` names no stored value, so the rows to fix are only in
    /// [`operator_detail`](ForgeMigrationsError::operator_detail): print it to the operator's
    /// console for this kind.
    RefusedData,
    /// The product's own declarations or setup are wrong, or do not fit the database (the
    /// migration sets do not assemble, the upgrade floor names no product migration, an `SQLite`
    /// pool of more than one connection, a preflight check configured for tables or columns the
    /// database does not have): a product bug, refused before anything changes.
    Misconfigured,
    /// The database or a migration failed: reading the history, the lock, running a migration,
    /// verifying the schema or the history it wrote, or the `SQLite` foreign-key checks. What was
    /// applied depends on the variant (see its docs); the cause is in
    /// [`operator_detail`](ForgeMigrationsError::operator_detail), for the operator's console or
    /// startup log only.
    Failed,
}

impl ForgeMigrationsErrorKind {
    /// The stable lowercase name, for logs and metrics: `refused_history`, `refused_data`,
    /// `misconfigured`, `failed`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RefusedHistory => "refused_history",
            Self::RefusedData => "refused_data",
            Self::Misconfigured => "misconfigured",
            Self::Failed => "failed",
        }
    }
}

impl ForgeMigrationsError {
    /// What this error means for the operator; see [`ForgeMigrationsErrorKind`].
    ///
    /// ```
    /// use aster_forge_db_migration::{ForgeMigrationsError, ForgeMigrationsErrorKind};
    ///
    /// /// At startup or in a CLI: `true` when the operator only has to act on the message.
    /// fn report(error: &ForgeMigrationsError) -> bool {
    ///     match error.kind() {
    ///         // Nothing changed; `Display` says what to do next.
    ///         ForgeMigrationsErrorKind::RefusedHistory => {
    ///             eprintln!("{error}");
    ///             true
    ///         }
    ///         // Nothing changed; the rows to fix are only in the operator detail.
    ///         ForgeMigrationsErrorKind::RefusedData => {
    ///             eprintln!("{}", error.operator_detail());
    ///             true
    ///         }
    ///         // The cause, with driver text: the operator's console only, never a response.
    ///         ForgeMigrationsErrorKind::Misconfigured | ForgeMigrationsErrorKind::Failed => {
    ///             eprintln!("{}", error.operator_detail());
    ///             false
    ///         }
    ///     }
    /// }
    /// ```
    #[must_use]
    pub const fn kind(&self) -> ForgeMigrationsErrorKind {
        match self {
            Self::UnknownHistory(_)
            | Self::BelowUpgradeFloor(_)
            | Self::UnanchoredProductHistory(_)
            | Self::UnknownProductHistory(_)
            | Self::ProductHistoryGap(_) => ForgeMigrationsErrorKind::RefusedHistory,
            Self::PreflightRefused(_) => ForgeMigrationsErrorKind::RefusedData,
            Self::Assembly(_)
            | Self::UnknownUpgradeFloor(_)
            | Self::SqliteWriterPool { .. }
            | Self::PreflightUnfit(_) => ForgeMigrationsErrorKind::Misconfigured,
            Self::History(_)
            | Self::UnrecordedAfterRun(_)
            | Self::Lock(_)
            | Self::Preflight(_)
            | Self::ForgeEntries(_)
            | Self::ProductMigrations(_)
            | Self::Schema(_)
            | Self::ProductHistory(_)
            | Self::SqliteForeignKeys(_)
            | Self::SqliteForeignKeyState { .. }
            | Self::ForeignKeyViolations(_) => ForgeMigrationsErrorKind::Failed,
        }
    }

    /// The full diagnostic, with the migration's own message: the failed statement's error, a
    /// product migration's `DbErr`, a refused legacy import, the rows a preflight refused.
    /// `Display` and `Debug` leave all of that out. [`Self::PreflightUnfit`] is the one variant
    /// whose `Debug` and source show a check's own error; by its contract that error holds no
    /// stored value.
    ///
    /// **For the operator at startup only (the console or the startup log). Never return it to a
    /// client, an HTTP response, an API error body or any user-facing surface: it may contain SQL
    /// fragments, values and connection details.**
    #[must_use]
    pub fn operator_detail(&self) -> OperatorDetail<'_> {
        crate::operator_detail::operator_detail(self)
    }
}

#[cfg(test)]
mod tests;
