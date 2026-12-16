//! The server check, [`check_server`] (#536): a `MySQL` server older than [`MYSQL_MINIMUM`], a
//! `MariaDB` or `TiDB` server, one whose version cannot be read, or one that logs statements is
//! refused at startup, before any migration or store runs on it. `PostgreSQL` and `SQLite` are not
//! checked here.

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use crate::{DbOpenError, DriverError, DriverStage, ServerProblem};

/// The oldest `MySQL` Forge supports. `CHECK` constraints are enforced only from 8.0.16 (older
/// servers parse and ignore them), and `aster_forge_db_migration`'s name-key fill uses row
/// constructors in a derived table, which need 8.0.19.
pub(super) const MYSQL_MINIMUM: ServerVersion = ServerVersion::new(8, 0, 19);

/// A database server's version, as its three numbers: what [`ServerProblem::TooOld`] reports,
/// never the server's own text.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ServerVersion {
    major: u16,
    minor: u16,
    patch: u16,
}

impl ServerVersion {
    /// `major.minor.patch`.
    #[must_use]
    pub const fn new(major: u16, minor: u16, patch: u16) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// The major version.
    #[must_use]
    pub const fn major(self) -> u16 {
        self.major
    }

    /// The minor version.
    #[must_use]
    pub const fn minor(self) -> u16 {
        self.minor
    }

    /// The patch version.
    #[must_use]
    pub const fn patch(self) -> u16 {
        self.patch
    }

    /// The leading `major.minor.patch` of a `MySQL` `VERSION()`, which may go on after the patch
    /// number with anything that is not a digit (`8.0.36-0ubuntu0.22.04.1`, `8.0.36-28` on
    /// Percona Server, `5.7.44-log`). `None` without three numbers.
    pub(super) fn parse_mysql(version: &str) -> Option<Self> {
        let mut rest = version;
        let mut numbers = [0_u16; 3];
        for (index, number) in numbers.iter_mut().enumerate() {
            if index > 0 {
                rest = rest.strip_prefix('.')?;
            }
            let digits = rest
                .find(|character: char| !character.is_ascii_digit())
                .unwrap_or(rest.len());
            if digits == 0 {
                return None;
            }
            let (leading, tail) = rest.split_at_checked(digits)?;
            *number = leading.parse().ok()?;
            rest = tail;
        }
        let [major, minor, patch] = numbers;
        Some(Self::new(major, minor, patch))
    }
}

impl std::fmt::Display for ServerVersion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// A server Forge does not support at all, whatever its version: [`ServerProblem::Unsupported`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnsupportedServer {
    /// `MariaDB` behind a `mysql://` URL (#174). Its version numbers are not `MySQL`'s, and a
    /// fresh migration fails partway on it.
    MariaDb,
    /// `TiDB` behind a `mysql://` URL. Its `VERSION()` starts with a fixed `MySQL` number
    /// (`8.0.11`) that says nothing about what it supports, and it lacks features Forge's and the
    /// products' schemas use (expression indexes, `MATCH … AGAINST`).
    TiDb,
}

impl std::fmt::Display for UnsupportedServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::MariaDb => "MariaDB",
            Self::TiDb => "TiDB",
        })
    }
}

/// Which server is behind a `mysql://` URL: [`check_server`]'s first query. It reads nothing a
/// server Forge refuses might lack (`TiDB` has no `@@log_bin`), so the refusal names the server.
const MYSQL_VERSION_QUERY: &str = "SELECT VERSION(), CAST((SELECT COUNT(*) FROM \
     information_schema.ENGINES WHERE ENGINE = 'Aria') AS SIGNED)";

/// How a supported server logs writes: [`check_server`]'s second query. The settings are the
/// session's, which are what this pool's writes are logged with.
const MYSQL_BINLOG_QUERY: &str = "SELECT CAST(@@log_bin AS SIGNED), @@binlog_format";

/// Whether the server has the Aria storage engine, which every `MariaDB` has and `MySQL` lacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AriaEngine {
    Present,
    Absent,
}

/// How the server logs this session's writes to its binary log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BinaryLog {
    /// As statements (`log_bin` on, `binlog_format=STATEMENT`): `MySQL` refuses a write at
    /// `READ COMMITTED`, the level Forge's write transactions run at (#799).
    Statements,
    /// Off, or as rows (`ROW`, or `MIXED`, which switches to rows at `READ COMMITTED`).
    Rows,
}

impl BinaryLog {
    /// The binary log of a server whose `@@log_bin` is `log_bin` (1 when on) and whose
    /// `@@binlog_format` is `format`.
    pub(super) fn of(log_bin: i64, format: Option<&str>) -> Self {
        if log_bin != 0 && format.is_some_and(|format| format.eq_ignore_ascii_case("STATEMENT")) {
            Self::Statements
        } else {
            Self::Rows
        }
    }
}

/// The refusal of a server whose binary log is `binary_log`, or `None` when its writes can be
/// logged.
pub(super) fn binlog_refusal(binary_log: BinaryLog) -> Option<ServerProblem> {
    match binary_log {
        BinaryLog::Statements => Some(ServerProblem::StatementBinlog),
        BinaryLog::Rows => None,
    }
}

/// The refusal of a server behind a `mysql://` URL whose `VERSION()` is `version` (`None` when it
/// returned no value) and that has the Aria storage engine or not, or `None` for a supported one.
pub(super) fn mysql_refusal(version: Option<&str>, aria: AriaEngine) -> Option<ServerProblem> {
    // MariaDB's VERSION() carries `-MariaDB` after the version
    // (https://mariadb.com/kb/en/version/), and its numbers (10.x, 11.x) would pass the MySQL
    // minimum. A server started with `--version=…` drops the suffix, so the Aria engine, which
    // every MariaDB has (it holds MariaDB's own internal temporary tables) and MySQL lacks, is
    // the second signal (https://mariadb.com/kb/en/aria/).
    if aria == AriaEngine::Present || version.is_some_and(|version| version.contains("-MariaDB")) {
        return Some(ServerProblem::Unsupported {
            server: UnsupportedServer::MariaDb,
            minimum: MYSQL_MINIMUM,
        });
    }
    // TiDB's VERSION() is `8.0.11` + `-TiDB-` + its release (`8.0.11-TiDB-v8.5.3-serverless`):
    // its source fixes the separator (`VersionSeparator`, "DON'T MODIFY THIS VALUE",
    // https://github.com/pingcap/tidb/blob/master/pkg/parser/mysql/const.go). Without this check
    // the leading number would be refused as an old MySQL. `tidb_version()` would need a second
    // statement that fails on MySQL. A TiDB whose `server-version` setting replaces the text
    // is not recognized: that hides the server on purpose.
    if version.is_some_and(|version| version.contains("-TiDB-")) {
        return Some(ServerProblem::Unsupported {
            server: UnsupportedServer::TiDb,
            minimum: MYSQL_MINIMUM,
        });
    }
    let Some(version) = version else {
        return Some(ServerProblem::VersionUnreadable {
            minimum: MYSQL_MINIMUM,
        });
    };
    match ServerVersion::parse_mysql(version) {
        None => Some(ServerProblem::VersionUnreadable {
            minimum: MYSQL_MINIMUM,
        }),
        Some(found) if found < MYSQL_MINIMUM => Some(ServerProblem::TooOld {
            found,
            minimum: MYSQL_MINIMUM,
        }),
        Some(_) => None,
    }
}

/// Refuses a server Forge does not support, with the same answers as
/// [`DatabaseOpen::open`](super::DatabaseOpen::open), which calls it once per pool it opens. A
/// product calls it on a connection it opened itself (an offline tool that needs a read-only
/// source or a single-session pool) before anything runs on it (#866).
///
/// Only a `mysql://` server is checked, with two statements, the second only for a server the
/// first accepts; `PostgreSQL` and `SQLite` pass without a query.
///
/// # Errors
///
/// [`DbOpenError::Server`] with [`ServerProblem::TooOld`], [`ServerProblem::Unsupported`],
/// [`ServerProblem::VersionUnreadable`] or [`ServerProblem::StatementBinlog`]; or
/// [`DbOpenError::Connect`] with the driver error of a query. Never [`DbOpenError::Config`].
pub async fn check_server(db: &DatabaseConnection) -> Result<(), DbOpenError> {
    let backend = db.get_database_backend();
    if backend != DatabaseBackend::MySql {
        return Ok(());
    }
    let failed = |error| DbOpenError::Connect(DriverError::new(DriverStage::Operation, error));
    let row = db
        .query_one_raw(Statement::from_string(backend, MYSQL_VERSION_QUERY))
        .await
        .map_err(failed)?;
    let (version, aria): (Option<String>, i64) = match row {
        Some(row) => (
            row.try_get_by_index(0).map_err(failed)?,
            row.try_get_by_index(1).map_err(failed)?,
        ),
        None => (None, 0),
    };
    let aria = if aria > 0 {
        AriaEngine::Present
    } else {
        AriaEngine::Absent
    };
    if let Some(problem) = mysql_refusal(version.as_deref(), aria) {
        return Err(DbOpenError::Server(problem));
    }
    let row = db
        .query_one_raw(Statement::from_string(backend, MYSQL_BINLOG_QUERY))
        .await
        .map_err(failed)?;
    let (log_bin, format): (i64, Option<String>) = match row {
        Some(row) => (
            row.try_get_by_index(0).map_err(failed)?,
            row.try_get_by_index(1).map_err(failed)?,
        ),
        None => (0, None),
    };
    binlog_refusal(BinaryLog::of(log_bin, format.as_deref()))
        .map_or(Ok(()), |problem| Err(DbOpenError::Server(problem)))
}

#[cfg(test)]
mod tests;
