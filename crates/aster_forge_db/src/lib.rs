//! Shared database utilities for Aster services.
//!
//! This crate contains framework-neutral `SeaORM` helpers: connection setup, retry policy, offset
//! pagination, full-text search query helpers, whitelisted sorting, transaction wrappers with
//! outcome-aware side effects and read snapshots, backend-aware row locking with the lock
//! witnesses a store's clock reads after (`lock`, `clock`), and the per-backend bind-parameter
//! limit that batch statements are split by.
//! Product migrations, entities, and repository-specific query logic intentionally remain outside
//! this crate.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

// One TLS backend per crate (#166): sqlx silently prefers native-tls when both are compiled in,
// and ring over aws-lc-rs, so a second one would leave the choice to a dependency edge.
#[cfg(any(
    all(feature = "rustls-aws-lc-rs", feature = "rustls-ring"),
    all(feature = "rustls-aws-lc-rs", feature = "native-tls"),
    all(feature = "rustls-ring", feature = "native-tls"),
))]
compile_error!(
    "aster_forge_db: features `rustls-aws-lc-rs`, `rustls-ring` and `native-tls` choose the \
     database TLS backend and are mutually exclusive; enable exactly one (or none), and find the \
     edge that enabled another with `cargo tree -e features -i aster_forge_db`"
);

pub mod bind_limit;
pub mod clock;
pub mod connection;

#[cfg(any(test, feature = "test-support"))]
pub mod interleave;
pub mod lock;
#[cfg(any(test, feature = "test-support"))]
pub mod lock_wait;
pub mod metrics;
pub mod pagination;
mod pause_point;
pub mod retry;
#[doc(hidden)]
pub mod schema;
pub mod search_query;
pub mod sort;
pub mod transaction;

pub use connection::{
    DEFAULT_POOL_SIZE, DEFAULT_RETRY_COUNT, Database, DatabaseConfig, DatabaseConfigInput,
    DatabaseOpen, DatabaseUrl, DbHandles, ping_database,
};
pub use metrics::{
    DbMetricBackend, DbMetricsRecorder, DbPoolMetric, DbQueryKind, DbQueryMetric,
    SharedDbMetricsRecorder,
};
pub use schema::{
    ForgeReady, ForgeStore, SchemaCheckError, SchemaGap, SchemaOutdated, SchemaPreflight,
    SchemaPreflightError, StoreNotReady, TableSpec, Verified,
};

/// Result type returned by database helpers.
pub type Result<T> = std::result::Result<T, DbError>;

/// Database failure classes that are stable enough for infrastructure retry decisions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DatabaseErrorKind {
    /// The database aborted the current transaction because of a deadlock.
    Deadlock,
    /// The database aborted the transaction because its serialization snapshot could not commit.
    SerializationFailure,
    /// The database rejected an operation after a lock wait timeout, or reported the
    /// database as busy/locked (`SQLite`).
    LockTimeout,
    /// A unique or primary-key constraint rejected the operation.
    UniqueConstraint,
    /// A foreign-key constraint rejected the operation.
    ForeignKeyConstraint,
}

impl DatabaseErrorKind {
    /// Returns whether the failure class is a transient locking conflict that a bounded
    /// retry at the correct boundary can resolve.
    #[must_use]
    pub fn is_transient_locking(self) -> bool {
        matches!(
            self,
            Self::Deadlock | Self::SerializationFailure | Self::LockTimeout
        )
    }
}

/// Classifies driver-native database errors without relying on localized messages.
///
/// Only the backends this build compiles (features `sqlite`, `postgres`, `mysql`) produce errors
/// to classify; a build without any classifies nothing.
#[must_use]
pub fn database_error_kind(error: &sea_orm::DbErr) -> Option<DatabaseErrorKind> {
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    {
        use sea_orm::sqlx::error::ErrorKind;
        use sea_orm::{DbErr, RuntimeErr};

        let sqlx_error = match error {
            DbErr::Exec(RuntimeErr::SqlxError(error))
            | DbErr::Query(RuntimeErr::SqlxError(error)) => error.as_ref(),
            _ => return None,
        };
        let sea_orm::sqlx::Error::Database(database_error) = sqlx_error else {
            return None;
        };

        let constraint = match database_error.kind() {
            ErrorKind::UniqueViolation => Some(DatabaseErrorKind::UniqueConstraint),
            ErrorKind::ForeignKeyViolation => Some(DatabaseErrorKind::ForeignKeyConstraint),
            _ => None,
        };
        #[cfg(feature = "mysql")]
        let mysql_number = database_error
            .try_downcast_ref::<sea_orm::sqlx::mysql::MySqlDatabaseError>()
            .map(sea_orm::sqlx::mysql::MySqlDatabaseError::number);
        #[cfg(not(feature = "mysql"))]
        let mysql_number = None;
        #[cfg(feature = "postgres")]
        let postgres_code = database_error
            .try_downcast_ref::<sea_orm::sqlx::postgres::PgDatabaseError>()
            .map(sea_orm::sqlx::postgres::PgDatabaseError::code);
        #[cfg(not(feature = "postgres"))]
        let postgres_code = None;
        #[cfg(feature = "sqlite")]
        let sqlite_code = database_error
            .try_downcast_ref::<sea_orm::sqlx::sqlite::SqliteError>()
            .and_then(|error| {
                use sea_orm::sqlx::error::DatabaseError;

                error.code()
            })
            .and_then(|code| code.parse::<i32>().ok());
        #[cfg(not(feature = "sqlite"))]
        let sqlite_code = None;
        database_error_kind_from_signals(constraint, mysql_number, postgres_code, sqlite_code)
    }
    #[cfg(not(any(feature = "sqlite", feature = "postgres", feature = "mysql")))]
    {
        let _ = error;
        None
    }
}

/// The classification from the driver's constraint kind and each backend's native code. It names
/// no driver type, so it is the same in every build.
#[cfg_attr(
    not(any(test, feature = "sqlite", feature = "postgres", feature = "mysql")),
    expect(
        dead_code,
        reason = "a build without a backend has no driver error to classify"
    )
)]
fn database_error_kind_from_signals(
    constraint: Option<DatabaseErrorKind>,
    mysql_number: Option<u16>,
    postgres_code: Option<&str>,
    sqlite_code: Option<i32>,
) -> Option<DatabaseErrorKind> {
    if constraint.is_some() {
        return constraint;
    }
    if let Some(number) = mysql_number {
        match number {
            1205 => return Some(DatabaseErrorKind::LockTimeout),
            1213 => return Some(DatabaseErrorKind::Deadlock),
            _ => {}
        }
    }
    if let Some(code) = postgres_code {
        match code {
            "40P01" => return Some(DatabaseErrorKind::Deadlock),
            "40001" => return Some(DatabaseErrorKind::SerializationFailure),
            "55P03" => return Some(DatabaseErrorKind::LockTimeout),
            _ => {}
        }
    }
    // SQLite reports lock contention through the extended result code; the primary code
    // lives in the low byte (e.g. SQLITE_BUSY_SNAPSHOT = 517 belongs to the SQLITE_BUSY = 5
    // family), so match on the masked value to cover the extended variants.
    match sqlite_code.map(|code| code & 0xFF) {
        Some(5 | 6) => Some(DatabaseErrorKind::LockTimeout),
        _ => None,
    }
}

/// Errors returned by database helpers.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// A database connection could not be established.
    #[error("database connection error: {0}")]
    DatabaseConnection(String),
    /// A database query, transaction, or setup operation failed.
    #[error("database operation error: {0}")]
    DatabaseOperation(String),
    /// A database operation error with a driver-native classification.
    #[error("database operation error: {message}")]
    DatabaseOperationClassified {
        /// Driver-reported failure message.
        message: String,
        /// Driver-native classification used for retry decisions.
        kind: DatabaseErrorKind,
    },
    /// The commit response was lost after the transaction may have been committed.
    #[error("database commit outcome unknown: {message}")]
    CommitOutcomeUnknown {
        /// Failure message from the lost commit exchange.
        message: String,
        /// Driver-native classification when one was observed; `None` means the outcome is
        /// entirely unknown.
        kind: Option<DatabaseErrorKind>,
    },
    /// Retry loop exhausted without a final operation error.
    #[error("retry exhausted")]
    RetryExhausted,
    /// Operation failed with an error that should not be retried.
    #[error("non-retryable error: {0}")]
    NonRetryable(String),
    /// The database URL requires TLS (`sslmode=require` and stricter on `PostgreSQL`,
    /// `ssl-mode=REQUIRED` and stricter on `MySQL`), but this crate was built without a TLS
    /// backend; the source names the feature to enable. Not retryable: nothing connected.
    #[error("the database URL requires TLS, which this build lacks")]
    Tls(#[source] aster_forge_tls::TlsNotCompiled),
    /// The database URL names no supported backend. Forge connects to `sqlite`,
    /// `postgres`/`postgresql` and `mysql` URLs only (`MariaDB` is not supported, #174). Returned
    /// by configuration validation, before any connection; not retryable.
    #[error(
        "unsupported database URL scheme {}: use a `sqlite:`, `postgres://`, `postgresql://` or `mysql://` URL",
        describe_scheme(.scheme.as_deref())
    )]
    UnsupportedUrlScheme {
        /// The URL's scheme, or `None` when the URL has no `scheme://` prefix (the text before
        /// a bare `:` may be a username, so it is not echoed).
        scheme: Option<String>,
    },
    /// The database URL names a backend this build does not compile: the product selected the
    /// backends (features `sqlite`, `postgres`, `mysql` of `aster_forge_db_migration`, or of
    /// `aster_forge_db` without it) and left this one out (#293). Returned by configuration
    /// validation, before any connection; not retryable.
    #[error(
        "the database URL names {backend:?}, which this build does not compile: enable the `{feature}` feature of aster_forge_db_migration (or of aster_forge_db when the product does not depend on aster_forge_db_migration)"
    )]
    BackendNotCompiled {
        /// The backend the URL names.
        backend: sea_orm::DatabaseBackend,
        /// The feature that compiles it, on `aster_forge_db_migration` and on `aster_forge_db`.
        feature: &'static str,
    },
}

fn describe_scheme(scheme: Option<&str>) -> String {
    scheme.map_or_else(|| "(none)".to_string(), |scheme| format!("`{scheme}`"))
}

impl DbError {
    /// Creates a database-connection error from a displayable error.
    pub fn database_connection(error: impl std::fmt::Display) -> Self {
        Self::DatabaseConnection(error.to_string())
    }

    /// Creates a database-operation error from a displayable error.
    pub fn database_operation(error: impl std::fmt::Display) -> Self {
        Self::DatabaseOperation(error.to_string())
    }

    /// Creates a database-operation error while preserving its driver-native classification.
    pub fn database_operation_classified(
        error: impl std::fmt::Display,
        kind: DatabaseErrorKind,
    ) -> Self {
        Self::DatabaseOperationClassified {
            message: error.to_string(),
            kind,
        }
    }

    /// Creates an error for a commit whose final server-side outcome is unknown.
    pub fn commit_outcome_unknown(
        error: impl std::fmt::Display,
        kind: Option<DatabaseErrorKind>,
    ) -> Self {
        Self::CommitOutcomeUnknown {
            message: error.to_string(),
            kind,
        }
    }

    /// Returns the driver-native classification, when one was available.
    #[must_use]
    pub fn database_error_kind(&self) -> Option<DatabaseErrorKind> {
        match self {
            Self::DatabaseOperationClassified { kind, .. } => Some(*kind),
            Self::CommitOutcomeUnknown { kind, .. } => *kind,
            _ => None,
        }
    }

    /// Returns whether this error came from a commit with an unknown final outcome.
    #[must_use]
    pub fn commit_outcome_is_unknown(&self) -> bool {
        matches!(self, Self::CommitOutcomeUnknown { .. })
    }

    /// Creates a non-retryable error from a displayable error.
    pub fn non_retryable(error: impl std::fmt::Display) -> Self {
        Self::NonRetryable(error.to_string())
    }

    /// Returns whether the error is considered retryable by `retry::with_retry`.
    ///
    /// Only connection failures and driver-classified transient locking conflicts
    /// (deadlock, serialization failure, lock timeout) qualify. Unclassified operation
    /// errors are not retried: without a driver classification there is no evidence the
    /// operation failed in a retry-safe way, so callers see the failure immediately.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::DatabaseConnection(_) => true,
            Self::DatabaseOperationClassified { kind, .. } => kind.is_transient_locking(),
            _ => false,
        }
    }
}

impl From<sea_orm::DbErr> for DbError {
    fn from(value: sea_orm::DbErr) -> Self {
        match database_error_kind(&value) {
            Some(kind) => Self::database_operation_classified(value, kind),
            None => Self::database_operation(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DatabaseErrorKind, DbError, database_error_kind_from_signals};

    #[test]
    fn database_error_kind_covers_common_driver_signals() {
        assert_eq!(
            database_error_kind_from_signals(None, Some(1213), None, None),
            Some(DatabaseErrorKind::Deadlock)
        );
        assert_eq!(
            database_error_kind_from_signals(None, Some(1205), None, None),
            Some(DatabaseErrorKind::LockTimeout)
        );
        assert_eq!(
            database_error_kind_from_signals(None, None, Some("40P01"), None),
            Some(DatabaseErrorKind::Deadlock)
        );
        assert_eq!(
            database_error_kind_from_signals(None, None, Some("40001"), None),
            Some(DatabaseErrorKind::SerializationFailure)
        );
        assert_eq!(
            database_error_kind_from_signals(None, None, Some("55P03"), None),
            Some(DatabaseErrorKind::LockTimeout)
        );
    }

    #[test]
    fn database_error_kind_covers_sqlite_busy_and_locked_families() {
        // SQLITE_BUSY = 5 and SQLITE_LOCKED = 6, including extended variants whose
        // high byte carries extra context (e.g. SQLITE_BUSY_SNAPSHOT = 517).
        for code in [5, 6, 261, 517, 262] {
            assert_eq!(
                database_error_kind_from_signals(None, None, None, Some(code)),
                Some(DatabaseErrorKind::LockTimeout),
                "sqlite code {code} should classify as a lock timeout"
            );
        }
        // SQLITE_ERROR = 1 and SQLITE_CONSTRAINT = 19 carry no retryable locking meaning.
        for code in [1, 19, 0] {
            assert_eq!(
                database_error_kind_from_signals(None, None, None, Some(code)),
                None,
                "sqlite code {code} should stay unclassified"
            );
        }
    }

    #[test]
    fn database_error_kind_prefers_cross_backend_constraint_kind() {
        assert_eq!(
            database_error_kind_from_signals(
                Some(DatabaseErrorKind::UniqueConstraint),
                Some(1213),
                None,
                None,
            ),
            Some(DatabaseErrorKind::UniqueConstraint)
        );
        assert_eq!(
            database_error_kind_from_signals(
                Some(DatabaseErrorKind::ForeignKeyConstraint),
                None,
                None,
                None
            ),
            Some(DatabaseErrorKind::ForeignKeyConstraint)
        );
        // A SQLite locking code must not override a cross-backend constraint kind.
        assert_eq!(
            database_error_kind_from_signals(
                Some(DatabaseErrorKind::UniqueConstraint),
                None,
                None,
                Some(5)
            ),
            Some(DatabaseErrorKind::UniqueConstraint)
        );
    }

    #[test]
    fn database_error_kind_ignores_unknown_or_non_driver_signals() {
        assert_eq!(
            database_error_kind_from_signals(None, Some(9999), Some("99999"), None,),
            None
        );
        assert_eq!(
            super::database_error_kind(&sea_orm::DbErr::Custom("not a driver error".to_string())),
            None
        );
    }

    #[test]
    fn db_error_constructors_preserve_messages() {
        assert_eq!(
            DbError::database_connection("offline").to_string(),
            "database connection error: offline"
        );
        assert_eq!(
            DbError::database_operation("bad query").to_string(),
            "database operation error: bad query"
        );
        assert_eq!(
            DbError::non_retryable("invalid config").to_string(),
            "non-retryable error: invalid config"
        );
        assert_eq!(DbError::RetryExhausted.to_string(), "retry exhausted");
    }

    #[test]
    fn retryable_classification_matches_error_kind() {
        assert!(DbError::database_connection("offline").is_retryable());
        for kind in [
            DatabaseErrorKind::Deadlock,
            DatabaseErrorKind::SerializationFailure,
            DatabaseErrorKind::LockTimeout,
        ] {
            assert!(
                DbError::database_operation_classified("conflict", kind).is_retryable(),
                "{kind:?} should be retryable"
            );
        }
        // Unclassified operation errors carry no evidence of retry safety.
        assert!(!DbError::database_operation("locked").is_retryable());
        for kind in [
            DatabaseErrorKind::UniqueConstraint,
            DatabaseErrorKind::ForeignKeyConstraint,
        ] {
            assert!(
                !DbError::database_operation_classified("constraint", kind).is_retryable(),
                "{kind:?} should not be retryable"
            );
        }
        assert!(!DbError::RetryExhausted.is_retryable());
        assert!(!DbError::non_retryable("invalid config").is_retryable());
    }

    #[test]
    fn commit_outcome_unknown_preserves_kind_and_marker() {
        let error = DbError::commit_outcome_unknown(
            "connection lost after COMMIT",
            Some(DatabaseErrorKind::Deadlock),
        );
        assert!(error.commit_outcome_is_unknown());
        assert_eq!(
            error.database_error_kind(),
            Some(DatabaseErrorKind::Deadlock)
        );
        assert!(!error.is_retryable());
    }

    #[test]
    fn sea_orm_errors_are_mapped_to_operation_errors() {
        let error = DbError::from(sea_orm::DbErr::Custom("custom failure".to_string()));

        assert!(matches!(error, DbError::DatabaseOperation(_)));
        assert!(error.to_string().contains("custom failure"));
    }
}
