//! The product's upgrade preflight (#874): the one place a product refuses an upgrade its data
//! cannot take, under the migration lock and before anything changes.
//!
//! [`super::run_product_migrations`] calls the preflight a product declares with
//! [`MigrationLockOptions::with_preflight`](crate::MigrationLockOptions::with_preflight) after it
//! classified both histories and before the first Forge entry runs. On `MySQL`, whose DDL commits
//! statement by statement, this is the last point where a refusal leaves the database exactly as
//! it was; on `SQLite` and `PostgreSQL` it is also the point where nothing has to be rolled back.
//! Every refusal of one upgrade belongs here, reported together, so the operator fixes them all
//! in one round.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;

use sea_orm_migration::SchemaManager;
use sea_orm_migration::sea_orm::{
    ConnectionTrait as _, DatabaseBackend, DatabaseExecutor, DbErr, QueryResult, Statement,
};

use crate::RefusalReport;

#[cfg(test)]
mod tests;

/// The future a [`ProductPreflight`] returns.
pub type PreflightFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), PreflightError>> + Send + 'a>>;

/// A product's upgrade preflight, declared with
/// [`MigrationLockOptions::with_preflight`](crate::MigrationLockOptions::with_preflight).
///
/// It receives the run's connection, read-only ([`PreflightConnection`]), and the product
/// migrations this run applies ([`PendingProductMigrations`]): a check runs only while the
/// migration it guards is pending. It runs every check and collects every refusal in one
/// [`PreflightRefusal`]; it is not called when the run applies no product migration.
///
/// ```ignore
/// pub fn database_migration_lock_options() -> MigrationLockOptions {
///     MigrationLockOptions::new(MIGRATION_LOCK_NAMESPACE).with_preflight(refusals)
/// }
///
/// fn refusals<'a>(
///     db: PreflightConnection<'a>,
///     pending: &'a PendingProductMigrations,
/// ) -> PreflightFuture<'a> {
///     Box::pin(async move {
///         let mut refusal = PreflightRefusal::new();
///         // Pending with the migration that created the table applied: the table exists (a
///         // history with a gap is refused before the preflight).
///         if pending.contains(PLAYER_NAME_KEYS) && !pending.contains(FOUNDATION) {
///             if let Some(refused) = player_names().check(&db).await? {
///                 refusal.push(refused);
///             }
///         }
///         refusal.finish()
///     })
/// }
/// ```
pub type ProductPreflight =
    for<'a> fn(PreflightConnection<'a>, &'a PendingProductMigrations) -> PreflightFuture<'a>;

/// The connection a check reads through: in a preflight the migration run's own, under its lock;
/// outside one, the connection [`Self::new`] is given.
///
/// **Read-only is the contract.** A preflight never writes, and a refusal does not undo a write:
/// when the preflight refuses (or a check does not fit), the run commits what the connection
/// wrote, on every backend. Only a failure rolls it back (a preflight statement that fails, or a
/// migration that fails after the preflight passed), and only where the run is one transaction:
/// on `SQLite`, and on `PostgreSQL` unless `MigrationLockOptions::without_postgres_transaction()`.
///
/// The type keeps the usual ways to write out of reach: it has no `execute`, gives no
/// `SchemaManager` or transaction, and is no `ConnectionTrait`, so no write helper accepts it.
/// The text of a [`Statement`] is not checked: a statement that writes breaks the contract. A test
/// that compares the database's contents before and after a refused run finds it.
pub struct PreflightConnection<'a> {
    executor: DatabaseExecutor<'a>,
}

impl<'a> PreflightConnection<'a> {
    /// Reads through `manager`'s connection or transaction: a product's command line before an
    /// upgrade (`SchemaManager::new(&db)`), a test of its check, or a migration that reads with
    /// the same readers its check uses.
    #[must_use]
    pub fn new(manager: &'a SchemaManager<'_>) -> Self {
        Self {
            executor: super::reborrow(manager.get_connection()),
        }
    }

    /// The run's own connection or transaction.
    pub(super) const fn in_run(executor: DatabaseExecutor<'a>) -> Self {
        Self { executor }
    }

    /// The executor, for Forge's own checks (`NameKeyColumns::check`), which keep the contract.
    #[cfg(feature = "name-key")]
    pub(crate) const fn executor(&self) -> &DatabaseExecutor<'a> {
        &self.executor
    }

    /// The database's backend.
    #[must_use]
    pub fn backend(&self) -> DatabaseBackend {
        self.executor.get_database_backend()
    }

    /// Every row `statement` returns. `statement` reads (see the type's contract).
    ///
    /// # Errors
    ///
    /// The driver's error when the statement fails.
    pub async fn query_all(&self, statement: Statement) -> Result<Vec<QueryResult>, DbErr> {
        self.executor.query_all_raw(statement).await
    }

    /// The first row `statement` returns. `statement` reads (see the type's contract).
    ///
    /// # Errors
    ///
    /// The driver's error when the statement fails.
    pub async fn query_one(&self, statement: Statement) -> Result<Option<QueryResult>, DbErr> {
        self.executor.query_one_raw(statement).await
    }

    /// Whether `table` exists, as a migration's `SchemaManager::has_table` reads it. The name is a
    /// value the catalog query compares, never part of its text.
    ///
    /// # Errors
    ///
    /// The driver's error when the catalog query fails.
    pub async fn has_table(&self, table: &str) -> Result<bool, DbErr> {
        self.schema().has_table(table).await
    }

    /// Whether `table` has `column`, as a migration's `SchemaManager::has_column` reads it. Both
    /// names are values the catalog query compares, never part of its text.
    ///
    /// # Errors
    ///
    /// The driver's error when the catalog query fails.
    pub async fn has_column(&self, table: &str, column: &str) -> Result<bool, DbErr> {
        self.schema().has_column(table, column).await
    }

    /// sea-orm-migration's catalog probes over the same connection; never handed out.
    fn schema(&self) -> SchemaManager<'_> {
        SchemaManager::new(super::reborrow(&self.executor))
    }
}

/// The product migrations a run applies, in run order: every pending one, or with
/// `testing::run_product_migrations_until` those up to its stop. Never empty: a run that applies
/// none does not call the preflight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingProductMigrations {
    names: Vec<String>,
}

impl PendingProductMigrations {
    pub(super) const fn new(names: Vec<String>) -> Self {
        Self { names }
    }

    /// Whether the run applies the migration `name`.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.names.iter().any(|pending| pending == name)
    }
}

/// One refusal a preflight check found: an error type of the check's own, pushed into the
/// preflight's [`PreflightRefusal`].
///
/// **Neither its `Display` nor its `Debug` writes a stored value**: both reach logs (`Display`
/// through [`ForgeMigrationsError`](crate::ForgeMigrationsError)'s). A type that holds stored
/// values writes its own `Debug`, or holds them in a type whose `Debug` leaves them out
/// (`NamedRow`). [`Self::report`] lists the refused items for the operator, stored values
/// included, and reaches the operator only through the startup error's `operator_detail()`.
pub trait RefusedCheck: Error + Send + Sync + 'static {
    /// The operator's report: what was refused and how to fix it, through [`RefusalReport`].
    fn report(&self) -> RefusalReport;
}

/// Every refusal of a preflight, in the order its checks pushed them.
///
/// `Display` and `Debug` write each refusal's `Display`, never its `Debug`; the operator's reports
/// are revealed only by the startup error's `operator_detail()`.
pub struct PreflightRefusal {
    refused: Vec<Box<dyn RefusedCheck>>,
    reports: OperatorReports,
}

impl PreflightRefusal {
    /// No refusal yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            refused: Vec::new(),
            reports: OperatorReports(String::new()),
        }
    }

    /// Adds a check's refusal.
    pub fn push(&mut self, refused: impl RefusedCheck) {
        if !self.refused.is_empty() {
            self.reports.0.push('\n');
        }
        self.reports.0.push_str(&refused.report().into_string());
        // Boxed: a preflight collects refusals of the checks' own types, which Forge cannot name.
        self.refused.push(Box::new(refused));
    }

    /// `Ok` without a refusal, the refusal otherwise: the preflight's result.
    /// [`PreflightError::Refused`] is never empty.
    ///
    /// # Errors
    ///
    /// [`PreflightError::Refused`] when a check refused.
    pub fn finish(self) -> Result<(), PreflightError> {
        if self.refused.is_empty() {
            Ok(())
        } else {
            Err(PreflightError::Refused(self))
        }
    }

    /// The reports of every refusal, for `operator_detail()`.
    pub(crate) const fn reports(&self) -> &OperatorReports {
        &self.reports
    }
}

impl Default for PreflightRefusal {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for PreflightRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreflightRefusal")
            .field("count", &self.refused.len())
            .field(
                "refused",
                &self
                    .refused
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl fmt::Display for PreflightRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, refused) in self.refused.iter().enumerate() {
            if index > 0 {
                formatter.write_str("; ")?;
            }
            write!(formatter, "{refused}")?;
        }
        Ok(())
    }
}

/// The reports of a [`PreflightRefusal`], one after another: the hidden part `operator_detail()`
/// reveals. Stored values may be in it: never for a log or a client.
pub(crate) struct OperatorReports(String);

impl fmt::Debug for OperatorReports {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OperatorReports(..)")
    }
}

impl fmt::Display for OperatorReports {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for OperatorReports {}

/// Why a preflight stopped the run.
#[derive(Debug)]
pub enum PreflightError {
    /// A check refused: nothing changed
    /// ([`ForgeMigrationsError::PreflightRefused`](crate::ForgeMigrationsError::PreflightRefused)).
    /// Never empty: [`PreflightRefusal::finish`] gives it, and a product cannot write it itself:
    ///
    /// ```compile_fail,E0603
    /// use aster_forge_db_migration::{PreflightError, PreflightRefusal};
    ///
    /// let empty = PreflightError::Refused(PreflightRefusal::new());
    /// ```
    #[non_exhaustive]
    Refused(PreflightRefusal),
    /// A statement failed
    /// ([`ForgeMigrationsError::Preflight`](crate::ForgeMigrationsError::Preflight)). A check
    /// that does not fit the database is [`Self::Unfit`].
    Database(DbErr),
    /// A check cannot run on this database as the product configured it: a name that is no
    /// identifier, a table or column it reads is missing, ids that repeat, or another state the
    /// release does not expect. A product bug or an unexpected schema, not rows to fix; nothing
    /// changed ([`ForgeMigrationsError::PreflightUnfit`](crate::ForgeMigrationsError::PreflightUnfit)).
    /// The check's own error type, which each check's conversion puts here case by case; a
    /// product gets it back by downcasting.
    ///
    /// Its `Display`, its `Debug` and its whole source chain write no stored value: all of them
    /// reach logs. A failed statement is always [`Self::Database`], never wrapped in here: the
    /// driver's text may quote a value.
    Unfit(Box<dyn Error + Send + Sync>),
}

impl From<DbErr> for PreflightError {
    fn from(error: DbErr) -> Self {
        Self::Database(error)
    }
}

/// A `NameKeyColumns::check` that failed (its refusal is its `Ok` value): a failed statement is
/// [`PreflightError::Database`], a configuration or table that does not fit is
/// [`PreflightError::Unfit`], and `fill`'s refusal (which `check` never returns) a refusal.
#[cfg(feature = "name-key")]
impl From<crate::NameKeyColumnsError> for PreflightError {
    fn from(error: crate::NameKeyColumnsError) -> Self {
        use crate::NameKeyColumnsError as E;
        match error {
            database @ E::Database(_) => Self::Database(DbErr::from(database)),
            E::Refused(refused) => {
                let mut refusal = PreflightRefusal::new();
                refusal.push(refused);
                Self::Refused(refusal)
            }
            unfit @ (E::InvalidName { .. }
            | E::NoTables
            | E::DuplicateTable { .. }
            | E::DuplicateColumn { .. }
            | E::TableMissing { .. }
            | E::ColumnMissing { .. }
            | E::IdNotUnique { .. }) => Self::Unfit(Box::new(unfit)),
        }
    }
}
