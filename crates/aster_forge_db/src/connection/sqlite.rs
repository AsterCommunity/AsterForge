//! The split `SQLite` reader pool: a read-only (`query_only`) pool next to the single writer
//! connection of a file-backed database. It needs the `SQLite` driver, so it compiles only with
//! the `sqlite` feature (#293).

use sea_orm::{ConnectOptions, DatabaseConnection};

use super::{
    DatabaseConfig, MIN_CONNECTIONS, SQLITE_BUSY_TIMEOUT_MS, SQLITE_BUSY_TIMEOUT_PRAGMA,
    connect_error, install_db_metrics, normalize_database_url,
};
use crate::metrics::SharedDbMetricsRecorder;
use crate::{DriverError, retry};

/// Connects the reader pool for a file-backed `SQLite` URL, retrying as the writer's connection
/// does; `None` for every other URL (other backends and in-memory `SQLite` read through the
/// writer).
pub(super) async fn connect_reader(
    config: &DatabaseConfig,
    url: &str,
    metrics: Option<&SharedDbMetricsRecorder>,
) -> Result<Option<DatabaseConnection>, DriverError> {
    let url = normalize_database_url(url);
    let split = ReaderPool::of(&url);
    aster_forge_logging::debug!(
        split = split == ReaderPool::Split,
        reason = split.as_str(),
        "database read/write split decided"
    );
    if split != ReaderPool::Split {
        return Ok(None);
    }
    let retry_config = retry::RetryConfig {
        max_retries: config.retry_count,
        ..retry::RetryConfig::connection()
    };
    let reader = retry::with_connect_retry("connect_reader", &retry_config, || {
        connect_reader_once(config, &url, metrics.cloned())
    })
    .await?;
    Ok(Some(reader))
}

/// Whether a URL gets a separate reader pool, and why not.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ReaderPool {
    /// A file-backed `SQLite` database: a read-only pool next to the single writer connection.
    Split,
    /// Another backend reads through the writer's pool.
    NotSqlite,
    /// An in-memory `SQLite` database exists only in its own connection, so it cannot split.
    InMemory,
}

impl ReaderPool {
    pub(super) fn of(normalized_url: &str) -> Self {
        if !normalized_url.starts_with("sqlite:") {
            Self::NotSqlite
        } else if is_memory_url(normalized_url) {
            Self::InMemory
        } else {
            Self::Split
        }
    }

    /// The `reason` log field.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Split => "file_backed_sqlite",
            Self::NotSqlite => "not_sqlite",
            Self::InMemory => "in_memory_sqlite",
        }
    }
}

async fn connect_reader_once(
    cfg: &DatabaseConfig,
    normalized_writer_url: &str,
    metrics: Option<SharedDbMetricsRecorder>,
) -> Result<DatabaseConnection, DriverError> {
    let reader_url = reader_url(normalized_writer_url);
    let max_connections = cfg.pool_size.max(1);
    aster_forge_logging::debug!(
        backend = "sqlite",
        role = "reader",
        max_connections,
        min_connections = MIN_CONNECTIONS,
        test_before_acquire = true,
        "database pool options resolved"
    );
    let mut opt = ConnectOptions::new(&reader_url);
    opt.max_connections(max_connections)
        .min_connections(MIN_CONNECTIONS)
        .sqlx_logging(false)
        .test_before_acquire(true)
        .map_sqlx_sqlite_pool_opts(|pool_options| {
            pool_options.after_connect(|conn, _meta| {
                Box::pin(async move {
                    use sea_orm::sqlx::Executor;

                    conn.execute(SQLITE_BUSY_TIMEOUT_PRAGMA).await?;
                    conn.execute("PRAGMA synchronous=NORMAL;").await?;
                    conn.execute("PRAGMA foreign_keys=ON;").await?;
                    conn.execute("PRAGMA query_only=ON;").await?;
                    Ok(())
                })
            })
        });

    let mut db = sea_orm::SqlxSqliteConnector::connect(opt)
        .await
        .map_err(connect_error)?;
    // Each new reader connection runs them in `after_connect`; the pool's first one already has.
    aster_forge_logging::debug!(
        role = "reader",
        busy_timeout_ms = SQLITE_BUSY_TIMEOUT_MS,
        synchronous = "normal",
        foreign_keys = true,
        query_only = true,
        "SQLite PRAGMAs applied"
    );
    install_db_metrics(&mut db, metrics);

    aster_forge_logging::info!(
        backend = "sqlite",
        role = "reader",
        max_connections,
        query_only = true,
        "database connected"
    );
    Ok(db)
}

fn is_memory_url(normalized_url: &str) -> bool {
    normalized_url == "sqlite::memory:"
        || normalized_url
            .split_once('?')
            .is_some_and(|(_, query)| query.split('&').any(|param| param == "mode=memory"))
}

pub(super) fn reader_url(normalized_writer_url: &str) -> String {
    let Some((base, query)) = normalized_writer_url.split_once('?') else {
        return format!("{normalized_writer_url}?mode=ro");
    };

    let mut saw_mode = false;
    let query = query
        .split('&')
        .filter(|param| !param.is_empty())
        .map(|param| {
            if param.starts_with("mode=") {
                saw_mode = true;
                "mode=ro"
            } else {
                param
            }
        })
        .collect::<Vec<_>>();

    if saw_mode {
        format!("{base}?{}", query.join("&"))
    } else if query.is_empty() {
        format!("{base}?mode=ro")
    } else {
        format!("{base}?mode=ro&{}", query.join("&"))
    }
}
