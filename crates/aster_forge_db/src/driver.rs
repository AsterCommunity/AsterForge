//! The driver failure inside a [`crate::DbError`] (#305): the raw `sea_orm::DbErr` together with
//! the structured signals Forge reads from it.
//!
//! Driver text echoes connection URLs (with credentials), SQL fragments and the values a
//! constraint rejected, so it never reaches `Display`, `Debug` or `source()`: a [`DriverError`]
//! prints only its [`DriverStage`], the class of the driver error, its [`DriverCode`] and its
//! [`DatabaseErrorKind`]. The raw error is reachable only through [`DriverError::driver`].

use crate::DatabaseErrorKind;
use sea_orm::DbErr;

/// What Forge was doing when the driver failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriverStage {
    /// No connection was obtained: connecting, or acquiring a connection from the pool, so no
    /// statement ran. Every `DbErr::Conn` and `DbErr::ConnectionAcquire` reports this stage,
    /// whatever Forge was doing (sea-orm reports a failed `BEGIN`, `COMMIT` or statement as
    /// `DbErr::Exec` or `DbErr::Query`).
    Connect,
    /// Beginning a transaction or read snapshot.
    Begin,
    /// A statement, a ping, or reading its result.
    Operation,
    /// Committing a transaction (the probe for an aborted `PostgreSQL` transaction included).
    Commit,
    /// Rolling a transaction back.
    Rollback,
    /// Closing a pool.
    Close,
}

impl DriverStage {
    /// The stage as a static `snake_case` string, the `stage` log field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Begin => "begin",
            Self::Operation => "operation",
            Self::Commit => "commit",
            Self::Rollback => "rollback",
            Self::Close => "close",
        }
    }
}

impl std::fmt::Display for DriverStage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A five-character SQLSTATE, as `PostgreSQL` reports it (for example `23505`).
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct SqlState([u8; 5]);

impl SqlState {
    /// The code; `None` unless it is five ASCII digits or uppercase letters.
    #[must_use]
    pub fn parse(code: &str) -> Option<Self> {
        let bytes: [u8; 5] = code.as_bytes().try_into().ok()?;
        bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase())
            .then_some(Self(bytes))
    }

    /// The code as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        // Only ASCII is ever stored (`parse`).
        std::str::from_utf8(&self.0).unwrap_or_default()
    }
}

impl std::fmt::Debug for SqlState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), formatter)
    }
}

impl std::fmt::Display for SqlState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The native code of a driver failure: what the server or the socket reported, never text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriverCode {
    /// A `PostgreSQL` SQLSTATE.
    SqlState(SqlState),
    /// A `MySQL` error number (for example `1062`, a duplicate entry).
    MySql(u16),
    /// A `SQLite` extended result code (for example `2067`, a unique constraint).
    Sqlite(i32),
    /// The kind of a socket error (for example `ConnectionRefused` while connecting).
    Io(std::io::ErrorKind),
}

impl std::fmt::Display for DriverCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SqlState(state) => write!(formatter, "sqlstate {state}"),
            Self::MySql(number) => write!(formatter, "mysql error {number}"),
            Self::Sqlite(code) => write!(formatter, "sqlite code {code}"),
            Self::Io(kind) => write!(formatter, "io {kind}"),
        }
    }
}

/// The `driver_code` log field: the [`DriverCode`], or `none`.
struct CodeField(Option<DriverCode>);

impl std::fmt::Display for CodeField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(code) => code.fmt(formatter),
            None => formatter.write_str("none"),
        }
    }
}

/// A database driver failure: the raw `sea_orm::DbErr` and the signals Forge reads from it.
///
/// `Display` and `Debug` print only the stage, the class of the driver error (named by Forge),
/// the [`DriverCode`] and the [`DatabaseErrorKind`], for example
/// `database operation failed (database error, sqlstate 23505, unique constraint)`. `source()`
/// is `None`: the driver error is not part of the chain, so no chain renderer prints its text.
/// Branch on [`Self::kind`] and [`Self::stage`]; [`Self::driver`] is for code that must read
/// the raw error and never logs it.
#[derive(Clone)]
pub struct DriverError {
    stage: DriverStage,
    class: &'static str,
    code: Option<DriverCode>,
    kind: Option<DatabaseErrorKind>,
    driver: DbErr,
}

impl DriverError {
    /// Wraps `driver`, which failed at `stage`, and reads its signals. A `DbErr::Conn` or
    /// `DbErr::ConnectionAcquire` is always [`DriverStage::Connect`]: no statement ran.
    #[must_use]
    pub fn new(stage: DriverStage, driver: DbErr) -> Self {
        let stage = if matches!(driver, DbErr::Conn(_) | DbErr::ConnectionAcquire(_)) {
            DriverStage::Connect
        } else {
            stage
        };
        let code = native_code(&driver);
        let kind = crate::database_error_kind(&driver);
        aster_forge_logging::trace!(
            stage = stage.as_str(),
            error_kind = kind.map_or("unclassified", DatabaseErrorKind::as_str),
            driver_code = %CodeField(code),
            "driver error classified"
        );
        Self {
            stage,
            class: class(&driver),
            code,
            kind,
            driver,
        }
    }

    /// What Forge was doing when the driver failed.
    #[must_use]
    pub fn stage(&self) -> DriverStage {
        self.stage
    }

    /// The driver-native classification ([`crate::database_error_kind`]), when there is one.
    #[must_use]
    pub fn kind(&self) -> Option<DatabaseErrorKind> {
        self.kind
    }

    /// The SQLSTATE, native error number or socket error kind, when the driver reported one.
    #[must_use]
    pub fn code(&self) -> Option<DriverCode> {
        self.code
    }

    /// The raw driver error. **Never log it** and never show it to a client: its text may
    /// contain SQL fragments, the values a constraint rejected, and connection details (hosts,
    /// user names, passwords). Classify through [`Self::kind`] and [`Self::code`] instead.
    #[must_use]
    pub fn driver(&self) -> &DbErr {
        &self.driver
    }

    /// The raw driver error, for an API that must return a `DbErr` (a `SeaORM` migration).
    /// **Never log it**, as for [`Self::driver`].
    #[must_use]
    pub fn into_driver(self) -> DbErr {
        self.driver
    }
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "database {} failed ({}", self.stage, self.class)?;
        if let Some(code) = self.code {
            write!(formatter, ", {code}")?;
        }
        if let Some(kind) = self.kind {
            write!(formatter, ", {kind}")?;
        }
        formatter.write_str(")")
    }
}

impl std::fmt::Debug for DriverError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DriverError")
            .field("stage", &self.stage)
            .field("class", &self.class)
            .field("code", &self.code)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl std::error::Error for DriverError {}

/// The class of a driver error, named by Forge from its variants alone.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DbErr` is `#[non_exhaustive]`: the ORM's own errors share the class a variant sea-orm adds later gets"
)]
fn class(error: &DbErr) -> &'static str {
    match error {
        DbErr::ConnectionAcquire(sea_orm::ConnAcquireErr::Timeout) => "pool timed out",
        DbErr::ConnectionAcquire(_) => "pool closed",
        DbErr::Conn(runtime) | DbErr::Exec(runtime) | DbErr::Query(runtime) => {
            runtime_class(runtime)
        }
        DbErr::RecordNotFound(_) => "record not found",
        DbErr::RecordNotInserted => "record not inserted",
        DbErr::RecordNotUpdated => "record not updated",
        DbErr::Custom(_) => "custom error",
        DbErr::Type(_) | DbErr::TryIntoErr { .. } | DbErr::ConvertFromU64(_) => "type error",
        DbErr::Json(_) => "json error",
        DbErr::Migration(_) => "migration error",
        DbErr::BackendNotSupported { .. } => "backend not supported",
        _ => "orm error",
    }
}

fn runtime_class(error: &sea_orm::RuntimeErr) -> &'static str {
    match error {
        #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
        sea_orm::RuntimeErr::SqlxError(error) => sqlx_class(error),
        _ => "internal error",
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`sqlx::Error` is `#[non_exhaustive]` with feature-gated variants; the rest are driver errors"
)]
fn sqlx_class(error: &sea_orm::sqlx::Error) -> &'static str {
    use sea_orm::sqlx::Error;

    match error {
        Error::Database(_) => "database error",
        Error::Io(_) => "io error",
        Error::Tls(_) => "tls error",
        Error::Configuration(_) | Error::InvalidArgument(_) => "configuration error",
        Error::Protocol(_) => "protocol error",
        Error::RowNotFound => "row not found",
        Error::TypeNotFound { .. }
        | Error::ColumnIndexOutOfBounds { .. }
        | Error::ColumnNotFound(_) => "column error",
        Error::ColumnDecode { .. } | Error::Decode(_) | Error::Encode(_) => "decode error",
        Error::PoolTimedOut => "pool timed out",
        Error::PoolClosed => "pool closed",
        Error::WorkerCrashed => "worker crashed",
        _ => "driver error",
    }
}

/// The SQLSTATE, native error number or socket error kind of a driver error, at any stage.
#[cfg_attr(
    any(feature = "sqlite", feature = "postgres", feature = "mysql"),
    expect(
        clippy::wildcard_enum_match_arm,
        reason = "`sqlx::Error` is `#[non_exhaustive]` with feature-gated variants; only database and socket errors carry a code"
    )
)]
fn native_code(error: &DbErr) -> Option<DriverCode> {
    #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
    {
        let (DbErr::Conn(sea_orm::RuntimeErr::SqlxError(error))
        | DbErr::Exec(sea_orm::RuntimeErr::SqlxError(error))
        | DbErr::Query(sea_orm::RuntimeErr::SqlxError(error))) = error
        else {
            return None;
        };
        match error.as_ref() {
            sea_orm::sqlx::Error::Database(database_error) => {
                let signals = crate::NativeSignals::of(database_error.as_ref());
                signals
                    .postgres_code
                    .and_then(SqlState::parse)
                    .map(DriverCode::SqlState)
                    .or(signals.mysql_number.map(DriverCode::MySql))
                    .or(signals.sqlite_code.map(DriverCode::Sqlite))
            }
            sea_orm::sqlx::Error::Io(io_error) => Some(DriverCode::Io(io_error.kind())),
            _ => None,
        }
    }
    #[cfg(not(any(feature = "sqlite", feature = "postgres", feature = "mysql")))]
    {
        let _ = error;
        None
    }
}

#[cfg(test)]
mod tests;
