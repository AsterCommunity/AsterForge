//! The split `SQLite` reader pool: a read-only (`query_only`) pool next to the single writer
//! connection of a file-backed database. It needs the `SQLite` driver, so it compiles only with
//! the `sqlite` feature (#293).

use sea_orm::{ConnectOptions, DatabaseConnection};

use super::{
    DatabaseConfig, install_db_metrics, normalize_database_url, redacted_connection_error,
};
use crate::metrics::SharedDbMetricsRecorder;
use crate::{Result, retry};

/// Connects the reader pool for a file-backed `SQLite` URL, retrying as the writer's connection
/// does; `None` for every other URL (other backends and in-memory `SQLite` read through the
/// writer).
pub(super) async fn connect_reader(
    config: &DatabaseConfig,
    metrics: Option<&SharedDbMetricsRecorder>,
) -> Result<Option<DatabaseConnection>> {
    let url = normalize_database_url(&config.url.resolve()?);
    if !reader_pool_enabled(&url) {
        return Ok(None);
    }
    let retry_config = retry::RetryConfig {
        max_retries: config.retry_count,
        ..retry::RetryConfig::connection()
    };
    let reader = retry::with_retry(&retry_config, || {
        connect_reader_once(config, &url, metrics.cloned())
    })
    .await?;
    Ok(Some(reader))
}

async fn connect_reader_once(
    cfg: &DatabaseConfig,
    normalized_writer_url: &str,
    metrics: Option<SharedDbMetricsRecorder>,
) -> Result<DatabaseConnection> {
    let reader_url = reader_url(normalized_writer_url);
    let max_connections = cfg.pool_size.max(1);
    let mut opt = ConnectOptions::new(&reader_url);
    opt.max_connections(max_connections)
        .min_connections(1)
        .sqlx_logging(false)
        .test_before_acquire(true)
        .map_sqlx_sqlite_pool_opts(|pool_options| {
            pool_options.after_connect(|conn, _meta| {
                Box::pin(async move {
                    use sea_orm::sqlx::Executor;

                    conn.execute("PRAGMA busy_timeout=15000;").await?;
                    conn.execute("PRAGMA synchronous=NORMAL;").await?;
                    conn.execute("PRAGMA foreign_keys=ON;").await?;
                    conn.execute("PRAGMA query_only=ON;").await?;
                    Ok(())
                })
            })
        });

    let mut db = sea_orm::SqlxSqliteConnector::connect(opt)
        .await
        .map_err(|error| redacted_connection_error(&error, &reader_url))?;
    install_db_metrics(&mut db, metrics);

    aster_forge_logging::info!(
        max_connections,
        "SQLite reader pool connected with query_only pragma"
    );
    Ok(db)
}

pub(super) fn reader_pool_enabled(normalized_url: &str) -> bool {
    normalized_url.starts_with("sqlite:") && !is_memory_url(normalized_url)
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
