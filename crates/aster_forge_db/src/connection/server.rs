//! The server check of [`DatabaseOpen::open`](super::DatabaseOpen::open) (#536): a `MySQL`
//! server older than [`MYSQL_MINIMUM`], a `MariaDB` server, or one whose version cannot be read
//! is refused at startup, before any migration or store runs on it. `PostgreSQL` and `SQLite` are
//! not checked here.

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use crate::{DbError, Result};

/// The oldest `MySQL` Forge supports. `CHECK` constraints are enforced only from 8.0.16 (older
/// servers parse and ignore them), and `aster_forge_db_migration`'s name-key fill uses row
/// constructors in a derived table, which need 8.0.19.
pub(super) const MYSQL_MINIMUM: ServerVersion = ServerVersion::new(8, 0, 19);

/// A database server's version, as its three numbers: what [`DbError::ServerTooOld`] reports,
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
            *number = rest[..digits].parse().ok()?;
            rest = &rest[digits..];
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

/// A server Forge does not support at all, whatever its version: [`DbError::ServerUnsupported`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnsupportedServer {
    /// `MariaDB` behind a `mysql://` URL (#174). Its version numbers are not `MySQL`'s, and a
    /// fresh migration fails partway on it.
    MariaDb,
}

impl std::fmt::Display for UnsupportedServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::MariaDb => "MariaDB",
        })
    }
}

/// The refusal of a `MySQL` server whose `VERSION()` is `version` (`None` when it returned no
/// value), or `None` for a supported one.
pub(super) fn mysql_refusal(version: Option<&str>) -> Option<DbError> {
    let Some(version) = version else {
        return Some(DbError::ServerVersionUnreadable {
            minimum: MYSQL_MINIMUM,
        });
    };
    // MariaDB's VERSION() always carries `-MariaDB` after the version
    // (https://mariadb.com/kb/en/version/), and its numbers (10.x, 11.x) would pass the MySQL
    // minimum.
    if version.contains("-MariaDB") {
        return Some(DbError::ServerUnsupported {
            server: UnsupportedServer::MariaDb,
            minimum: MYSQL_MINIMUM,
        });
    }
    match ServerVersion::parse_mysql(version) {
        None => Some(DbError::ServerVersionUnreadable {
            minimum: MYSQL_MINIMUM,
        }),
        Some(found) if found < MYSQL_MINIMUM => Some(DbError::ServerTooOld {
            found,
            minimum: MYSQL_MINIMUM,
        }),
        Some(_) => None,
    }
}

/// Refuses a `MySQL` server Forge does not support; other backends pass without a query.
///
/// # Errors
///
/// [`DbError::ServerTooOld`], [`DbError::ServerUnsupported`] or
/// [`DbError::ServerVersionUnreadable`]; or the driver error of `SELECT VERSION()`.
pub(super) async fn check(db: &DatabaseConnection) -> Result<()> {
    let backend = db.get_database_backend();
    if backend != DatabaseBackend::MySql {
        return Ok(());
    }
    let version: Option<String> = db
        .query_one_raw(Statement::from_string(backend, "SELECT VERSION()"))
        .await?
        .map(|row| row.try_get_by_index(0))
        .transpose()?;
    mysql_refusal(version.as_deref()).map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests;
