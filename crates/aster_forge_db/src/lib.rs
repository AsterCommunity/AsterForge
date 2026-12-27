//! Shared database utilities for Aster services.
//!
//! This crate contains framework-neutral `SeaORM` helpers: connection setup, retry policy,
//! full-text search query helpers, whitelisted sorting, transaction wrappers with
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
// so a second one would leave the choice to a dependency edge.
#[cfg(all(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
compile_error!(
    "aster_forge_db: features `rustls-aws-lc-rs` and `native-tls` choose the database TLS backend \
     and are mutually exclusive; enable exactly one (or none), and find the edge that enabled the \
     other with `cargo tree -e features -i aster_forge_db`"
);

pub mod bind_limit;
pub mod clock;
mod connection;
mod driver;
pub mod lock;
mod metrics;
mod pause_point;
pub mod retention;
pub mod retry;
pub mod schema;
pub mod search_query;
pub mod sort;
mod sql;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
pub mod transaction;

pub use connection::{
    DEFAULT_RETRY_COUNT, DatabaseConfig, DatabaseConfigInput, DatabaseOpen, DbHandles, DbWriter,
    ServerVersion, UnsupportedServer, check_server,
};
pub use driver::{DriverCode, DriverError, DriverStage, SqlState};
pub use metrics::{
    DbMetricBackend, DbMetricsRecorder, DbPoolMetric, DbQueryKind, DbQueryMetric, DbQueryOutcome,
    SharedDbMetricsRecorder,
};
pub use sql::ExecuteSql;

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
    /// Another integrity constraint rejected the operation, by the backend's code alone: a
    /// not-null, check or exclusion constraint, a foreign key the backend does not report as one
    /// (`SQLite` enforces `ON DELETE RESTRICT` through trigger code: `SQLITE_CONSTRAINT_TRIGGER`),
    /// or a trigger that raises an integrity error. `PostgreSQL`: SQLSTATE class `23`. `MySQL`:
    /// SQLSTATE class `23` not already named unique or foreign key (`1048` `ER_BAD_NULL_ERROR`, a
    /// trigger's `SIGNAL SQLSTATE '23000'`, `1644` `ER_SIGNAL_EXCEPTION`, say) except `1052`
    /// `ER_NON_UNIQ_ERROR`, an ambiguous column, which is a fault in the SQL; and `3819`
    /// `ER_CHECK_CONSTRAINT_VIOLATED` and `1364` `ER_NO_DEFAULT_FOR_FIELD`, whose SQLSTATE is
    /// `HY000` (<https://dev.mysql.com/doc/mysql-errors/8.4/en/server-error-reference.html>).
    /// `SQLite`: primary result code `19` `SQLITE_CONSTRAINT`, every extended code of it.
    ///
    /// A unique or foreign-key violation the driver names keeps its own kind; see
    /// [`Self::is_integrity_constraint`] for all three. A trigger that raises another class is not
    /// this kind: `PostgreSQL`'s `RAISE EXCEPTION` without an `ERRCODE` is `P0001`, and `MySQL`'s
    /// usual `SIGNAL SQLSTATE '45000'` is class `45`.
    IntegrityConstraint,
    /// A query that must match a row matched none: sea-orm's `DbErr::RecordNotFound` (from
    /// `require_one`, or reading back an inserted or updated model that is gone, #979). The
    /// database did not refuse a statement; because the same error can follow a readback after
    /// an insert or update, [`DbError::kind`] stays [`DbErrorKind::OutcomeUnknown`] (a caller
    /// that knows its operation wrote nothing may treat it as rolled back). It is not
    /// automatically retried ([`DbError::is_retryable`] is false), and products map it to their
    /// not-found response without intercepting `sea_orm::DbErr`.
    NotFound,
    /// The connection to the server was lost: the socket closed or broke (`std::io::Error` kinds
    /// `UnexpectedEof`, `ConnectionReset`, `ConnectionAborted`, `BrokenPipe`, `NotConnected`), or
    /// the server ended the session (`PostgreSQL` SQLSTATE `57P01` `admin_shutdown`, `57P02`
    /// `crash_shutdown`, `57P03` `cannot_connect_now`; `MySQL` `1053` server shutdown, `4031`
    /// disconnected for inactivity).
    ///
    /// Not a transient locking conflict and not retried by [`DbError::is_retryable`]: whether the
    /// statement in flight ran is unknown, so replaying a non-idempotent autocommit write could
    /// apply it twice. A caller whose writes are idempotent (an idempotency key, an upsert by key)
    /// opts in to retrying it; a lost `COMMIT` is [`DbError::CommitOutcomeUnknown`] with this kind.
    ConnectionLost,
    /// The server refuses writes: it is read-only, for example a primary that a failover demoted
    /// (`PostgreSQL` `25006` `read_only_sql_transaction`; `MySQL` `1290` with `read_only` or
    /// `super_read_only`, `1836` `ER_READ_ONLY_MODE`; the `SQLite` `SQLITE_READONLY` family).
    /// Nothing was written; whether a retry helps depends on the deployment, so
    /// [`DbError::is_retryable`] does not retry it.
    ReadOnly,
    /// The server cancelled the statement: a cancel request (`PostgreSQL` `pg_cancel_backend`,
    /// `MySQL` `KILL QUERY`, as a [`RetryConfig::within`](crate::retry::RetryConfig::within)
    /// deadline sends) or a statement timeout. `PostgreSQL` `57014` `query_canceled` is both;
    /// `MySQL` `1317` `ER_QUERY_INTERRUPTED` and `3024` `ER_QUERY_TIMEOUT` (`max_execution_time`).
    /// The connection stays open; a statement in a transaction fails it. Not retried: whoever
    /// cancelled wants it to stop.
    QueryCancelled,
}

impl DatabaseErrorKind {
    /// The kind as a static `snake_case` string, the `error_kind` log field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deadlock => "deadlock",
            Self::SerializationFailure => "serialization_failure",
            Self::LockTimeout => "lock_timeout",
            Self::UniqueConstraint => "unique_constraint",
            Self::ForeignKeyConstraint => "foreign_key_constraint",
            Self::IntegrityConstraint => "integrity_constraint",
            Self::NotFound => "not_found",
            Self::ConnectionLost => "connection_lost",
            Self::ReadOnly => "read_only",
            Self::QueryCancelled => "query_cancelled",
        }
    }

    /// Whether an integrity constraint rejected the operation: [`Self::UniqueConstraint`],
    /// [`Self::ForeignKeyConstraint`] or [`Self::IntegrityConstraint`]. The database refused this
    /// statement's rows; nothing about the connection or the server is wrong.
    #[must_use]
    pub const fn is_integrity_constraint(self) -> bool {
        matches!(
            self,
            Self::UniqueConstraint | Self::ForeignKeyConstraint | Self::IntegrityConstraint
        )
    }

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

/// The `backend` log field of `backend`: `"sqlite"`, `"postgres"` or `"mysql"`, and `"other"` for a
/// backend Forge does not support.
#[must_use]
pub const fn backend_name(backend: sea_orm::DatabaseBackend) -> &'static str {
    match backend {
        sea_orm::DatabaseBackend::Sqlite => "sqlite",
        sea_orm::DatabaseBackend::Postgres => "postgres",
        sea_orm::DatabaseBackend::MySql => "mysql",
        _ => "other",
    }
}

/// Classifies driver-native database errors without relying on localized messages. Also
/// classifies sea-orm's `DbErr::RecordNotFound` as [`DatabaseErrorKind::NotFound`] in every
/// build (#979).
///
/// Only the backends this build compiles (features `sqlite`, `postgres`, `mysql`) produce
/// driver errors to classify; a build without any classifies only the ORM's not-found result.
#[must_use]
#[cfg_attr(
    any(feature = "sqlite", feature = "postgres", feature = "mysql"),
    expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DbErr`, `sqlx::Error` and `sqlx::error::ErrorKind` are `#[non_exhaustive]` (and `sqlx::Error` has feature-gated variants); only the cases listed classify"
    )
)]
pub fn database_error_kind(error: &sea_orm::DbErr) -> Option<DatabaseErrorKind> {
    if matches!(error, sea_orm::DbErr::RecordNotFound(_)) {
        return Some(DatabaseErrorKind::NotFound);
    }
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    {
        use sea_orm::sqlx::error::ErrorKind;
        use sea_orm::{DbErr, RuntimeErr};

        let sqlx_error = match error {
            DbErr::Exec(RuntimeErr::SqlxError(error))
            | DbErr::Query(RuntimeErr::SqlxError(error)) => error.as_ref(),
            _ => return None,
        };
        let database_error = match sqlx_error {
            sea_orm::sqlx::Error::Database(database_error) => database_error,
            sea_orm::sqlx::Error::Io(io_error) => return connection_lost(io_error.kind()),
            _ => return None,
        };

        let constraint = match database_error.kind() {
            ErrorKind::UniqueViolation => Some(DatabaseErrorKind::UniqueConstraint),
            ErrorKind::ForeignKeyViolation => Some(DatabaseErrorKind::ForeignKeyConstraint),
            _ => None,
        };
        let NativeSignals {
            mysql_number,
            mysql_sqlstate,
            postgres_code,
            sqlite_code,
        } = NativeSignals::of(database_error.as_ref());
        database_error_kind_from_signals(
            constraint,
            mysql_number,
            mysql_sqlstate,
            postgres_code,
            sqlite_code,
        )
    }
    #[cfg(not(any(feature = "sqlite", feature = "postgres", feature = "mysql")))]
    {
        let _ = error;
        None
    }
}

/// Whether `error` is a value of a row the statement returned that does not decode into its Rust
/// type: out of the type's range (an `int` past `i32::MAX` in a `SQLite` column), a time the
/// driver cannot parse, `PostgreSQL`'s `infinity`. The statement ran and the connection is fine;
/// the row holds something the application never wrote. A caller that reads rows one at a time
/// can leave that row out instead of failing (`aster_forge_tasks` quarantines such a task).
/// Connection, statement, lock and constraint errors are not.
///
/// **For reads only.** The error comes from decoding a returned row, after the statement ran: on
/// a write with `RETURNING` (`insert … returning`, `exec_with_returning`) the same error means
/// the write **took effect** and only its returned row did not decode, so the write is not to be
/// treated as refused or retried as if nothing happened.
#[must_use]
pub fn is_row_decode_failure(error: &sea_orm::DbErr) -> bool {
    match error {
        sea_orm::DbErr::Type(_) | sea_orm::DbErr::TryIntoErr { .. } => true,
        #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
        sea_orm::DbErr::Query(sea_orm::RuntimeErr::SqlxError(error)) => matches!(
            error.as_ref(),
            sea_orm::sqlx::Error::ColumnDecode { .. } | sea_orm::sqlx::Error::Decode(_)
        ),
        _ => false,
    }
}

/// The native codes of a driver database error, for the compiled backends: the one place that
/// downcasts to each backend's error type ([`database_error_kind`] and [`DriverError`]'s code).
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
struct NativeSignals<'a> {
    mysql_number: Option<u16>,
    mysql_sqlstate: Option<&'a str>,
    postgres_code: Option<&'a str>,
    sqlite_code: Option<i32>,
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
impl<'a> NativeSignals<'a> {
    fn of(database_error: &'a (dyn sea_orm::sqlx::error::DatabaseError + 'static)) -> Self {
        #[cfg(feature = "mysql")]
        let mysql = database_error.try_downcast_ref::<sea_orm::sqlx::mysql::MySqlDatabaseError>();
        #[cfg(feature = "mysql")]
        let (mysql_number, mysql_sqlstate) = (
            mysql.map(sea_orm::sqlx::mysql::MySqlDatabaseError::number),
            mysql.and_then(sea_orm::sqlx::mysql::MySqlDatabaseError::code),
        );
        #[cfg(not(feature = "mysql"))]
        let (mysql_number, mysql_sqlstate) = (None, None);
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
        Self {
            mysql_number,
            mysql_sqlstate,
            postgres_code,
            sqlite_code,
        }
    }
}

/// A socket error that means the connection is gone, by its [`std::io::ErrorKind`] alone (never
/// its message, which differs per platform and locale). Other kinds (a refused or timed-out
/// connect, for instance) are not a lost connection: nothing was connected.
#[cfg_attr(
    not(any(test, feature = "sqlite", feature = "postgres", feature = "mysql")),
    expect(
        dead_code,
        reason = "a build without a backend has no driver error to classify"
    )
)]
fn connection_lost(kind: std::io::ErrorKind) -> Option<DatabaseErrorKind> {
    use std::io::ErrorKind;

    matches!(
        kind,
        ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::NotConnected
    )
    .then_some(DatabaseErrorKind::ConnectionLost)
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
    mysql_sqlstate: Option<&str>,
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
            // ER_SERVER_SHUTDOWN and ER_CLIENT_INTERACTION_TIMEOUT: the server ends the session
            // (`tests/connection_lost.rs` triggers both).
            1053 | 4031 => return Some(DatabaseErrorKind::ConnectionLost),
            // ER_OPTION_PREVENTS_STATEMENT names the option only in its text, but `read_only` and
            // `super_read_only` are the ones that refuse writes; ER_READ_ONLY_MODE.
            1290 | 1836 => return Some(DatabaseErrorKind::ReadOnly),
            // ER_QUERY_INTERRUPTED (`KILL QUERY`) and ER_QUERY_TIMEOUT (`max_execution_time`).
            1317 | 3024 => return Some(DatabaseErrorKind::QueryCancelled),
            // ER_NO_DEFAULT_FOR_FIELD and ER_CHECK_CONSTRAINT_VIOLATED: integrity errors whose
            // SQLSTATE is HY000.
            1364 | 3819 => return Some(DatabaseErrorKind::IntegrityConstraint),
            // ER_NON_UNIQ_ERROR ("column is ambiguous"): a fault in the SQL that MySQL files under
            // SQLSTATE 23000 (server error reference, 1052); never an integrity refusal.
            1052 => return None,
            _ => {}
        }
    }
    // SQLSTATE class 23, integrity constraint violation (SQL standard), on both servers.
    if mysql_sqlstate
        .or(postgres_code)
        .is_some_and(|code| code.starts_with("23"))
    {
        return Some(DatabaseErrorKind::IntegrityConstraint);
    }
    if let Some(code) = postgres_code {
        match code {
            "40P01" => return Some(DatabaseErrorKind::Deadlock),
            "40001" => return Some(DatabaseErrorKind::SerializationFailure),
            "55P03" => return Some(DatabaseErrorKind::LockTimeout),
            // admin_shutdown (`pg_terminate_backend`, a shutdown), crash_shutdown,
            // cannot_connect_now: class 57, the server ended the session.
            "57P01" | "57P02" | "57P03" => return Some(DatabaseErrorKind::ConnectionLost),
            "25006" => return Some(DatabaseErrorKind::ReadOnly),
            // query_canceled: a cancel request or `statement_timeout`.
            "57014" => return Some(DatabaseErrorKind::QueryCancelled),
            _ => {}
        }
    }
    // SQLite reports lock contention through the extended result code; the primary code
    // lives in the low byte (e.g. SQLITE_BUSY_SNAPSHOT = 517 belongs to the SQLITE_BUSY = 5
    // family), so match on the masked value to cover the extended variants.
    match sqlite_code.map(|code| code & 0xFF) {
        Some(5 | 6) => Some(DatabaseErrorKind::LockTimeout),
        // SQLITE_READONLY: the database or its file is read-only.
        Some(8) => Some(DatabaseErrorKind::ReadOnly),
        // SQLITE_CONSTRAINT: every extended code, SQLITE_CONSTRAINT_TRIGGER (a `RESTRICT` key, a
        // trigger's `RAISE`) included.
        Some(19) => Some(DatabaseErrorKind::IntegrityConstraint),
        _ => None,
    }
}

/// What a transaction's deadline cut ([`DbError::PastDeadline`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadlineCut {
    /// A statement (or the wait for one): the transaction rolled back.
    Statement,
    /// The `COMMIT` in flight: the outcome is unknown.
    Commit,
}

/// Errors returned by database helpers at run time: statements, transactions, pools.
///
/// Opening a database fails with a [`DbOpenError`] instead (#611): configuration, connection and
/// server refusals happen once, at startup.
///
/// `Display` and `Debug` never contain driver text, SQL, values or URLs: a driver failure is a
/// [`DriverError`], which prints only its structured signals and keeps the raw `sea_orm::DbErr`
/// behind [`DriverError::driver`]. Branch on [`Self::kind`] (and, for the driver's class, on
/// [`Self::database_error_kind`] and [`Self::is_retryable`]), never on the text. The enum is not
/// `#[non_exhaustive]` (root `AGENTS.md` R7): a new variant is a breaking change, and a mapping
/// that matches the variants must handle it.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// The driver failed: connecting ([`DriverStage::Connect`]), beginning, running a statement,
    /// committing with a known outcome (the server rolled back), rolling back or closing.
    #[error(transparent)]
    Driver(DriverError),
    /// The commit failed without evidence that the server rolled back: the transaction may have
    /// committed. The [`DriverError`] is at [`DriverStage::Commit`]; its kind, when there is one,
    /// is a lost connection or another failure that proves nothing about the outcome.
    #[error("the database commit outcome is unknown")]
    CommitOutcomeUnknown(#[source] DriverError),
    /// The transaction passed the deadline of its
    /// [`RetryConfig::within`](crate::retry::RetryConfig::within): its statement in flight was
    /// cancelled on the server and it rolled back, or, with [`DeadlineCut::Commit`], its `COMMIT`
    /// was in flight and the outcome is unknown. Never retried.
    #[error("the database transaction passed its {} ms deadline", .deadline.as_millis())]
    PastDeadline {
        /// The deadline.
        deadline: std::time::Duration,
        /// What the deadline cut: a statement (the transaction rolled back) or the `COMMIT` (it
        /// may have committed).
        cut: DeadlineCut,
    },
    /// A store inferred a failure class from what the database returned without an error (a
    /// key taken when the insert ran and its row gone at the read that followed): no driver error
    /// exists, and `kind` classifies it as the driver would have.
    #[error("{what} (classified as {kind})")]
    Inferred {
        /// The classification.
        kind: DatabaseErrorKind,
        /// What the store observed, fixed text chosen by the store.
        what: &'static str,
    },
}

/// What a [`DbError`] means for the caller, from [`DbError::kind`]: whether the work may have
/// been written, and so whether running it again is safe. Forge classifies every variant in one
/// exhaustive `match`, so a new variant compiles only once classified.
///
/// Only [`Self::Unavailable`] is always safe to repeat; [`Self::RolledBack`] is safe to repeat
/// when [`DbError::is_retryable`] says the cause is transient; [`Self::OutcomeUnknown`] never is,
/// without reading back first.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum DbErrorKind {
    /// The work wrote nothing that stays, on evidence: the server refused a statement with an
    /// error of its own (a constraint, a deadlock, a statement timeout, `KILL QUERY`) or it
    /// affected no row, a store inferred a conflict, a lost `BEGIN` or `ROLLBACK` left no
    /// transaction, or `PostgreSQL`'s probe found a `COMMIT` was never sent. Return the error so
    /// the transaction rolls back; running the work again is safe when [`DbError::is_retryable`]
    /// says the cause is transient.
    RolledBack,
    /// The work may have been applied: the `COMMIT` failed or a deadline cut it without evidence
    /// of a rollback, or a statement failed without a server answer (an I/O, TLS or protocol
    /// failure, a lost connection, a crashed driver worker, a row that did not decode after a
    /// `RETURNING` write), so an autocommit write may have applied. Read back (reconcile) instead
    /// of repeating it. A failed pool close is here too: it proves nothing about the work before
    /// it.
    ///
    /// A connection lost inside a transaction is reported here too, although the server aborts
    /// the uncommitted transaction: where a driver error becomes a [`DbError`], nothing tells
    /// whether a transaction was open. The cost is a read-back, never a duplicate.
    OutcomeUnknown,
    /// The statement never reached the server: no connection was obtained (connecting, the pool's
    /// acquire timeout, a closed pool, a failed acquire check). Safe to repeat.
    Unavailable,
}

impl DbErrorKind {
    /// The stable lowercase name, for logs and metrics: `rolled_back`, `outcome_unknown`,
    /// `unavailable`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RolledBack => "rolled_back",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Opening a database failed (#611): [`DatabaseConfig::validate`] and [`DatabaseConfigInput`]
/// refused the configuration, [`DatabaseOpen::open`] could not connect or refused the server,
/// [`check_server`] refused the server or could not query it, or [`DbWriter::attach_reader`]
/// could not connect the reader. These happen at startup and stop it: none is retried by Forge
/// after its connection retries, and `Display` says what the operator changes.
///
/// Branch on [`Self::kind`]. The enum is not `#[non_exhaustive]` (root `AGENTS.md` R7).
#[derive(Debug, thiserror::Error)]
pub enum DbOpenError {
    /// The configuration was refused before any connection.
    #[error(transparent)]
    Config(DbConfigProblem),
    /// No connection could be made once the configured retries ran out, the driver refused an
    /// option of the URL (not retried; [`Self::kind`] is then
    /// [`DbOpenErrorKind::Misconfigured`]), or the session setup (`SQLite` PRAGMAs, reading the
    /// `MySQL` version, also in [`check_server`]) failed on it.
    #[error("the database connection could not be opened")]
    Connect(#[source] DriverError),
    /// The server is one Forge does not support (#536).
    #[error(transparent)]
    Server(ServerProblem),
}

/// What a [`DbOpenError`] means for the operator, from [`DbOpenError::kind`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum DbOpenErrorKind {
    /// The configuration is wrong: Forge refused it before connecting (an empty or unusable URL, a
    /// pool size of zero, a scheme, backend or TLS this build does not compile), or the driver
    /// refused an option of the URL (an unknown `SQLite` option, an invalid `sslmode`). Fix the
    /// configuration or the build.
    Misconfigured,
    /// The connection failed: the server could not be reached or refused the credentials, or the
    /// session could not be set up. Check the server, the network and the credentials.
    Unreachable,
    /// The server answered and is one Forge does not support: upgrade or replace it.
    UnsupportedServer,
}

impl DbOpenErrorKind {
    /// The stable lowercase name, for logs and metrics: `misconfigured`, `unreachable`,
    /// `unsupported_server`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Misconfigured => "misconfigured",
            Self::Unreachable => "unreachable",
            Self::UnsupportedServer => "unsupported_server",
        }
    }
}

impl DbOpenError {
    /// What this error means for the operator; see [`DbOpenErrorKind`].
    #[must_use]
    pub fn kind(&self) -> DbOpenErrorKind {
        match self {
            Self::Config(_) => DbOpenErrorKind::Misconfigured,
            Self::Connect(driver) if driver_refused_configuration(driver) => {
                DbOpenErrorKind::Misconfigured
            }
            Self::Connect(_) => DbOpenErrorKind::Unreachable,
            Self::Server(_) => DbOpenErrorKind::UnsupportedServer,
        }
    }
}

impl From<DbConfigProblem> for DbOpenError {
    fn from(problem: DbConfigProblem) -> Self {
        Self::Config(problem)
    }
}

/// A database configuration refused before connecting ([`DbOpenError::Config`]). Not retryable.
#[derive(Debug, thiserror::Error)]
pub enum DbConfigProblem {
    /// The database URL (`database.url`) is empty or only whitespace: no database is configured.
    #[error("invalid database configuration: the database URL (`database.url`) is empty")]
    EmptyUrl,
    /// The base URL of [`aster_forge_utils::url::CredentialedUrl::Credentials`] cannot take the
    /// credentials: it
    /// is not an absolute URL with a host, already has userinfo, or refuses a user name or
    /// password. The source says which; it names no part of the URL.
    #[error("invalid database configuration: the database base URL cannot take the credentials")]
    BaseUrl(#[source] aster_forge_utils::UtilsError),
    /// `pool_size` is zero.
    #[error("invalid database configuration: pool_size must be at least 1")]
    ZeroPoolSize,
    /// The database URL names no supported backend. Forge connects to `sqlite`,
    /// `postgres`/`postgresql` and `mysql` URLs only (`MariaDB` is not supported, #174).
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
    /// `aster_forge_db` without it) and left this one out (#293).
    #[error(
        "the database URL names {backend:?}, which this build does not compile: enable the `{feature}` feature of aster_forge_db_migration (or of aster_forge_db when the product does not depend on aster_forge_db_migration)"
    )]
    BackendNotCompiled {
        /// The backend the URL names.
        backend: sea_orm::DatabaseBackend,
        /// The feature that compiles it, on `aster_forge_db_migration` and on `aster_forge_db`.
        feature: &'static str,
    },
    /// The database URL requires TLS (`sslmode=require` and stricter on `PostgreSQL`,
    /// `ssl-mode=REQUIRED` and stricter on `MySQL`), but this crate was built without a TLS
    /// backend; the source names the feature to enable.
    #[error("the database URL requires TLS, which this build lacks")]
    TlsNotCompiled(#[source] aster_forge_tls::TlsNotCompiled),
}

/// A `MySQL` server Forge refuses at [`DatabaseOpen::open`], once it connected, or at
/// [`check_server`] (#536): [`DbOpenError::Server`].
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ServerProblem {
    /// The `MySQL` server is older than the oldest version Forge supports: an older one ignores
    /// `CHECK` constraints or fails a migration partway.
    #[error(
        "the MySQL server is version {found}, and Forge requires MySQL {minimum} or later: upgrade the server"
    )]
    TooOld {
        /// The server's version.
        found: ServerVersion,
        /// The oldest version Forge supports.
        minimum: ServerVersion,
    },
    /// The server behind a `mysql://` URL is one Forge does not support at any version.
    #[error(
        "the server behind the mysql:// URL is {server}, which Forge does not support: use MySQL {minimum} or later, or PostgreSQL"
    )]
    Unsupported {
        /// The server.
        server: UnsupportedServer,
        /// The oldest `MySQL` Forge supports.
        minimum: ServerVersion,
    },
    /// The `MySQL` server's `VERSION()` has no `major.minor.patch` Forge can read, so it cannot
    /// tell whether the server is supported.
    #[error(
        "the MySQL server's version could not be read, and Forge requires MySQL {minimum} or later"
    )]
    VersionUnreadable {
        /// The oldest version Forge supports.
        minimum: ServerVersion,
    },
    /// The `MySQL` server logs this connection's writes to its binary log as statements
    /// (`log_bin` on, `binlog_format=STATEMENT`), which it refuses at `READ COMMITTED`, the level
    /// Forge's write transactions run at (#799).
    #[error(
        "the MySQL server writes its binary log as statements (binlog_format=STATEMENT), which MySQL refuses for Forge's READ COMMITTED write transactions: set binlog_format=ROW (the default) or MIXED"
    )]
    StatementBinlog,
}

fn describe_scheme(scheme: Option<&str>) -> String {
    scheme.map_or_else(|| "(none)".to_string(), |scheme| format!("`{scheme}`"))
}

impl DbError {
    /// The driver-native classification: the [`DriverError`]'s kind, or the kind of
    /// [`Self::Inferred`].
    #[must_use]
    pub fn database_error_kind(&self) -> Option<DatabaseErrorKind> {
        match self {
            Self::Driver(driver) | Self::CommitOutcomeUnknown(driver) => driver.kind(),
            Self::Inferred { kind, .. } => Some(*kind),
            Self::PastDeadline { .. } => None,
        }
    }

    /// The `error_kind` log field: the [`DatabaseErrorKind`] as a string, `"past_deadline"` for
    /// [`Self::PastDeadline`], and `"unclassified"` for any other error.
    #[must_use]
    pub(crate) fn error_kind(&self) -> &'static str {
        match (self, self.database_error_kind()) {
            (_, Some(kind)) => kind.as_str(),
            (Self::PastDeadline { .. }, None) => "past_deadline",
            (_, None) => "unclassified",
        }
    }

    /// What this error means for the caller; see [`DbErrorKind`].
    ///
    /// ```
    /// use aster_forge_db::{DbError, DbErrorKind};
    ///
    /// /// The response a product gives for a failed write.
    /// fn status(error: &DbError) -> u16 {
    ///     match error.kind() {
    ///         // Nothing was written; a transient conflict may be retried.
    ///         DbErrorKind::RolledBack if error.is_retryable() => 409,
    ///         DbErrorKind::RolledBack => 500,
    ///         // It may have been written: the client reads it back before repeating it.
    ///         DbErrorKind::OutcomeUnknown => 500,
    ///         DbErrorKind::Unavailable => 503,
    ///     }
    /// }
    /// ```
    #[must_use]
    pub fn kind(&self) -> DbErrorKind {
        match self {
            Self::Driver(driver) => match driver.stage() {
                // No connection was obtained: every pool acquire failure is `DbErr::Conn` or
                // `DbErr::ConnectionAcquire` (sea-orm's `sqlx_conn_acquire_err`), which
                // `DriverError::new` reports at `Connect`. No statement was sent.
                DriverStage::Connect => DbErrorKind::Unavailable,
                // A statement failed: `RolledBack` only on evidence that it applied nothing.
                DriverStage::Operation if statement_refused(driver) => DbErrorKind::RolledBack,
                // Any other statement failure may have followed an applied write, and a failed
                // pool close is no evidence about the work before it.
                DriverStage::Operation | DriverStage::Close => DbErrorKind::OutcomeUnknown,
                // A lost `BEGIN` or `ROLLBACK` leaves no transaction; a `Driver` error at `COMMIT`
                // is one known not to have committed (`PostgreSQL`'s probe found the session gone
                // before `COMMIT` was sent).
                DriverStage::Begin | DriverStage::Rollback | DriverStage::Commit => {
                    DbErrorKind::RolledBack
                }
            },
            Self::CommitOutcomeUnknown(_)
            | Self::PastDeadline {
                cut: DeadlineCut::Commit,
                ..
            } => DbErrorKind::OutcomeUnknown,
            Self::PastDeadline {
                cut: DeadlineCut::Statement,
                ..
            }
            | Self::Inferred { .. } => DbErrorKind::RolledBack,
        }
    }

    /// Whether the failure is transient and nothing ran: connection setup retries exactly these,
    /// and a transaction runner's product predicate can select them.
    ///
    /// Only a failure to obtain a connection ([`DriverStage::Connect`]: no statement ran) and a
    /// transient locking conflict (deadlock, serialization failure, lock timeout, from the driver
    /// or [`Self::Inferred`]) qualify. Unclassified driver errors are not retried: without a
    /// driver classification there is no evidence the operation failed in a retry-safe way. Nor
    /// is [`DatabaseErrorKind::ConnectionLost`] (the statement may have run; callers whose
    /// writes are idempotent opt in to retrying it), an unknown commit outcome or a passed deadline.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Driver(driver) => driver_is_retryable(driver),
            Self::Inferred { kind, .. } => kind.is_transient_locking(),
            Self::CommitOutcomeUnknown(_) | Self::PastDeadline { .. } => false,
        }
    }
}

/// Whether a failed statement is known to have applied nothing: the server answered it with an
/// error of its own (a SQLSTATE or `MySQL` code: a constraint, a deadlock, a statement timeout,
/// `KILL QUERY`), other than one that ends the session, or sea-orm saw it affect no row, or
/// refused it for the backend before sending it. Anything else (an I/O, TLS or protocol failure,
/// a crashed worker, a row that did not decode after a `RETURNING` write, or `RecordNotFound`
/// that can follow an insert/update's readback) may have followed an applied write.
fn statement_refused(driver: &DriverError) -> bool {
    match driver.driver() {
        // The statement ran and affected no row, or sea-orm refused it before sending it.
        sea_orm::DbErr::RecordNotInserted
        | sea_orm::DbErr::RecordNotUpdated
        | sea_orm::DbErr::BackendNotSupported { .. } => true,
        #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
        sea_orm::DbErr::Exec(sea_orm::RuntimeErr::SqlxError(error))
        | sea_orm::DbErr::Query(sea_orm::RuntimeErr::SqlxError(error)) => {
            matches!(**error, sea_orm::sqlx::Error::Database(_))
                && driver.kind() != Some(DatabaseErrorKind::ConnectionLost)
        }
        _ => false,
    }
}

/// [`DbError::is_retryable`] of a [`DbError::Driver`]: no connection was obtained (unless the
/// driver refused the configuration, which another attempt repeats), or a transient locking
/// conflict.
pub(crate) fn driver_is_retryable(driver: &DriverError) -> bool {
    (driver.stage() == DriverStage::Connect && !driver_refused_configuration(driver))
        || driver
            .kind()
            .is_some_and(DatabaseErrorKind::is_transient_locking)
}

/// A connect the driver refused for its configuration, not for the server or the network: sqlx's
/// typed `Error::Configuration` (an option of the URL it cannot parse, such as an unknown `SQLite`
/// option or an invalid `sslmode`), which sea-orm passes through as `DbErr::Conn` when it parses
/// the URL into the backend's connect options. Only at [`DriverStage::Connect`]; never decided
/// from the text.
fn driver_refused_configuration(driver: &DriverError) -> bool {
    if driver.stage() != DriverStage::Connect {
        return false;
    }
    match driver.driver() {
        #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
        sea_orm::DbErr::Conn(sea_orm::RuntimeErr::SqlxError(error)) => {
            matches!(**error, sea_orm::sqlx::Error::Configuration(_))
        }
        _ => false,
    }
}

impl From<sea_orm::DbErr> for DbError {
    /// A [`DbError::Driver`] at [`DriverStage::Operation`], or at [`DriverStage::Connect`] for
    /// `DbErr::Conn` and `DbErr::ConnectionAcquire` ([`DriverError::new`]).
    fn from(value: sea_orm::DbErr) -> Self {
        Self::Driver(DriverError::new(DriverStage::Operation, value))
    }
}

impl std::fmt::Display for DatabaseErrorKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Deadlock => "deadlock",
            Self::SerializationFailure => "serialization failure",
            Self::LockTimeout => "lock timeout",
            Self::UniqueConstraint => "unique constraint",
            Self::ForeignKeyConstraint => "foreign key constraint",
            Self::IntegrityConstraint => "integrity constraint",
            Self::NotFound => "not found",
            Self::ConnectionLost => "connection lost",
            Self::ReadOnly => "read only",
            Self::QueryCancelled => "query cancelled",
        })
    }
}

#[cfg(test)]
mod tests;
