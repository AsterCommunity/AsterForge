//! Database connection helpers and `SQLite` reader/writer pool setup.
//!
//! The module wraps `SeaORM` connection creation with retry behavior, optional metrics callbacks, and
//! SQLite-specific pooling rules. `SQLite` writer connections are constrained so transaction
//! serialization is explicit, while read-only handles can still be split out when the URL supports
//! it.

use crate::{DbError, Result, retry};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, SqlxSqliteConnector};
use std::sync::Arc;

use aster_forge_metrics::{
    DbMetricBackend, DbQueryKind, DbQueryMetric, NoopDbMetrics, SharedDbMetricsRecorder,
};

/// Database connection URL input.
#[derive(Clone, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum DatabaseUrl {
    /// A complete database URL. Existing percent-encoded URLs use this compatibility mode.
    Url(String),
    /// A base URL without userinfo plus raw credentials that Forge injects safely.
    Credentials {
        /// Absolute database URL without username or password.
        base_url: String,
        /// Raw username, without percent encoding.
        #[serde(default, skip_serializing)]
        username: Option<String>,
        /// Raw password, without percent encoding.
        #[serde(default, skip_serializing)]
        password: Option<String>,
    },
}

impl DatabaseUrl {
    /// Creates a separated-credentials database URL input.
    pub fn credentials(
        base_url: impl Into<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        Self::Credentials {
            base_url: base_url.into(),
            username,
            password,
        }
    }

    /// Returns the complete URL when this input uses compatibility mode.
    #[must_use]
    pub fn as_url(&self) -> Option<&str> {
        match self {
            Self::Url(url) => Some(url),
            Self::Credentials { .. } => None,
        }
    }

    /// Returns the complete URL mutably when this input uses compatibility mode.
    pub fn as_url_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Url(url) => Some(url),
            Self::Credentials { .. } => None,
        }
    }

    fn resolve(&self) -> Result<String> {
        match self {
            Self::Url(url) => Ok(url.clone()),
            Self::Credentials {
                base_url,
                username,
                password,
            } => aster_forge_utils::url::url_with_credentials(
                base_url,
                username.as_deref(),
                password.as_deref(),
                "database base URL",
            )
            .map(std::convert::Into::into)
            .map_err(|error| {
                DbError::non_retryable(format!(
                    "invalid database connection configuration: {error}"
                ))
            }),
        }
    }
}

impl std::fmt::Debug for DatabaseUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Url(_) => formatter.write_str("DatabaseUrl::Url(<redacted>)"),
            Self::Credentials { .. } => formatter.write_str("DatabaseUrl::Credentials(<redacted>)"),
        }
    }
}

impl From<String> for DatabaseUrl {
    fn from(url: String) -> Self {
        Self::Url(url)
    }
}

impl From<&str> for DatabaseUrl {
    fn from(url: &str) -> Self {
        Self::Url(url.to_string())
    }
}

/// Database connection configuration.
#[derive(Clone, Debug)]
pub struct DatabaseConfig {
    /// Database URL understood by SeaORM/sqlx.
    pub url: DatabaseUrl,
    /// Maximum pool size for non-SQLite connections and `SQLite` reader pools.
    pub pool_size: u32,
    /// Number of retries for connection establishment.
    pub retry_count: u32,
}

impl DatabaseConfig {
    /// Creates a config with conservative default pool and retry settings.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: DatabaseUrl::Url(url.into()),
            pool_size: 5,
            retry_count: 3,
        }
    }

    /// Creates a config from a base URL and raw credentials.
    pub fn with_credentials(
        base_url: impl Into<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        Self {
            url: DatabaseUrl::credentials(base_url, username, password),
            pool_size: 5,
            retry_count: 3,
        }
    }
}

/// Pair of writer and reader database handles.
#[derive(Clone)]
pub struct DbHandles {
    writer: DatabaseConnection,
    reader: DatabaseConnection,
    sqlite_read_write_split: bool,
}

impl DbHandles {
    /// Reads native pool state without SQL, network access or fictitious reader pools.
    /// The caller supplies an application-unique, static pool identity (for example
    /// "main" or "audit"); the emitted pool names are "main.writer" / "main.reader".
    /// Never derive identity from connection URLs, credentials, tenants or runtime IDs.
    #[expect(
        clippy::match_wildcard_for_single_variants,
        reason = "SeaORM feature unification may add mock/proxy connection variants; unsupported transports have no native SQLx pool"
    )]
    pub fn record_pool_metrics(
        &self,
        identity: &'static str,
        metrics: &dyn aster_forge_metrics::MetricsRecorder,
    ) {
        fn record(
            db: &DatabaseConnection,
            name: &str,
            metrics: &dyn aster_forge_metrics::MetricsRecorder,
        ) {
            macro_rules! snapshot {
                ($pool:expr) => {{
                    let pool = $pool;
                    let idle = u32::try_from(pool.num_idle()).unwrap_or(u32::MAX);
                    metrics.db_pool(
                        name,
                        idle,
                        pool.size().saturating_sub(idle),
                        Some(pool.options().get_max_connections()),
                    );
                }};
            }
            match &db.inner {
                sea_orm::DatabaseConnectionType::SqlxPostgresPoolConnection(_) => {
                    snapshot!(db.get_postgres_connection_pool());
                }
                sea_orm::DatabaseConnectionType::SqlxMySqlPoolConnection(_) => {
                    snapshot!(db.get_mysql_connection_pool());
                }
                sea_orm::DatabaseConnectionType::SqlxSqlitePoolConnection(_) => {
                    snapshot!(db.get_sqlite_connection_pool());
                }
                _ => {}
            }
        }
        record(&self.writer, &format!("{identity}.writer"), metrics);
        if self.sqlite_read_write_split {
            record(&self.reader, &format!("{identity}.reader"), metrics);
        }
    }

    /// Creates writer/reader handles backed by the same connection.
    #[must_use]
    pub fn single(db: DatabaseConnection) -> Self {
        Self {
            writer: db.clone(),
            reader: db,
            sqlite_read_write_split: false,
        }
    }

    /// Returns the writer connection.
    #[must_use]
    pub fn writer(&self) -> &DatabaseConnection {
        &self.writer
    }

    /// Returns the reader connection.
    #[must_use]
    pub fn reader(&self) -> &DatabaseConnection {
        &self.reader
    }

    /// Returns whether `SQLite` writer and reader use separate pools.
    #[must_use]
    pub fn sqlite_read_write_split(&self) -> bool {
        self.sqlite_read_write_split
    }

    /// Closes the underlying database pools.
    ///
    /// Split `SQLite` handles own two independent pools, so both reader and writer must be closed.
    /// Single-handle configurations clone the same pool into both fields and only close the writer
    /// once.
    ///
    /// Both pools are always asked to close, even when the reader close fails: an early return
    /// would leak the writer pool (`SQLite` WAL/file handles) with no way to retry, because `close`
    /// consumes the handles. The reader error, being the first failure, is the one returned.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn close(self) -> Result<()> {
        let reader_result = if self.sqlite_read_write_split {
            Some(self.reader.close().await)
        } else {
            None
        };
        let writer_result = self.writer.close().await;
        first_close_error(reader_result, writer_result)
    }
}

/// Returns the first close failure after both pools have been asked to close.
fn first_close_error(
    reader: Option<std::result::Result<(), sea_orm::DbErr>>,
    writer: std::result::Result<(), sea_orm::DbErr>,
) -> Result<()> {
    if let Some(Err(error)) = reader {
        return Err(DbError::from(error));
    }
    writer.map_err(DbError::from)
}

/// Connects to the configured database and installs a metrics callback.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn connect_with_metrics(
    cfg: &DatabaseConfig,
    metrics: SharedDbMetricsRecorder,
) -> Result<DatabaseConnection> {
    let url = cfg.url.resolve()?;
    let retry_config = retry::RetryConfig {
        max_retries: cfg.retry_count,
        ..retry::RetryConfig::connection()
    };
    retry::with_retry(&retry_config, || {
        Box::pin(connect_once(cfg, &url, metrics.clone()))
    })
    .await
}

/// Connects to the configured database without metrics.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn connect(cfg: &DatabaseConfig) -> Result<DatabaseConnection> {
    connect_with_metrics(cfg, Arc::new(NoopDbMetrics)).await
}

/// Creates reader/writer handles for an existing writer connection and metrics recorder.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn connect_reader_for_writer_with_metrics(
    cfg: &DatabaseConfig,
    writer: DatabaseConnection,
    metrics: SharedDbMetricsRecorder,
) -> Result<DbHandles> {
    let url = normalize_database_url(&cfg.url.resolve()?);
    if !sqlite_reader_pool_enabled(&url) {
        return Ok(DbHandles::single(writer));
    }

    let retry_config = retry::RetryConfig {
        max_retries: cfg.retry_count,
        ..retry::RetryConfig::connection()
    };
    let reader = retry::with_retry(&retry_config, || {
        connect_sqlite_reader_once(cfg, &url, metrics.clone())
    })
    .await?;
    Ok(DbHandles {
        writer,
        reader,
        sqlite_read_write_split: true,
    })
}

/// Creates reader/writer handles for an existing writer connection without metrics.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn connect_reader_for_writer(
    cfg: &DatabaseConfig,
    writer: DatabaseConnection,
) -> Result<DbHandles> {
    connect_reader_for_writer_with_metrics(cfg, writer, Arc::new(NoopDbMetrics)).await
}

fn redacted_connection_error(error: &impl std::fmt::Display, url: &str) -> DbError {
    let mut message = error.to_string();
    if !url.is_empty() {
        message = message.replace(url, "<redacted database URL>");
    }
    // Drivers may echo either the full URL or individual raw/percent-encoded userinfo fields.
    if let Ok(parsed) = aster_forge_utils::url::parse_url(url, "database URL") {
        let mut secrets = Vec::new();
        for encoded in [Some(parsed.username()), parsed.password()]
            .into_iter()
            .flatten()
        {
            if encoded.is_empty() {
                continue;
            }
            secrets.push(encoded.to_owned());
            let decoded = percent_decode_userinfo(encoded);
            if !decoded.is_empty() {
                secrets.push(decoded);
            }
        }
        // A shorter username must not split a longer password before it can be redacted.
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        secrets.dedup();
        for secret in secrets {
            message = message.replace(&secret, "<redacted>");
        }
    }
    DbError::database_connection(message)
}

fn percent_decode_userinfo(value: &str) -> String {
    // URL parsing canonicalizes percent escapes, so decode only valid hex pairs.
    let mut bytes = Vec::with_capacity(value.len());
    let mut remaining = value.as_bytes();
    while let Some((&first, rest)) = remaining.split_first() {
        if first == b'%' && rest.len() >= 2 {
            let hex = |byte: u8| {
                char::from(byte)
                    .to_digit(16)
                    .and_then(|v| u8::try_from(v).ok())
            };
            if let (Some(high), Some(low)) = (hex(rest[0]), hex(rest[1])) {
                bytes.push(high * 16 + low);
                remaining = &rest[2..];
                continue;
            }
        }
        bytes.push(first);
        remaining = rest;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn connect_once(
    cfg: &DatabaseConfig,
    database_url: &str,
    metrics: SharedDbMetricsRecorder,
) -> Result<DatabaseConnection> {
    let url = normalize_database_url(database_url);
    let is_sqlite = url.starts_with("sqlite:");
    // SQLite relies on a single pooled connection so concurrent writers are serialized at
    // connection acquisition; repo-layer "lock" helpers do not emulate row locks there.
    let max_connections = if is_sqlite { 1 } else { cfg.pool_size };

    let mut opt = ConnectOptions::new(&url);
    opt.max_connections(max_connections)
        .min_connections(1)
        .sqlx_logging(false)
        .test_before_acquire(true);

    // SeaORM's generic Database::connect() pre-validates URLs with url::Url::parse(),
    // which rejects Windows-style SQLite paths containing backslashes. Route SQLite
    // through sqlx's dedicated connector instead so platform-native paths keep working.
    let db = if is_sqlite {
        SqlxSqliteConnector::connect(opt)
            .await
            .map_err(|error| redacted_connection_error(&error, &url))?
    } else {
        Database::connect(opt)
            .await
            .map_err(|error| redacted_connection_error(&error, &url))?
    };

    let backend = db.get_database_backend();
    tracing::info!(backend = ?backend, "database connected");

    if is_sqlite {
        tracing::info!(max_connections, "applying SQLite PRAGMA optimizations");
        // PRAGMA failures classify through DbError::from: transient lock contention
        // (SQLITE_BUSY while another process initializes the file) stays retryable,
        // persistent failures (permissions, corrupt file) fail fast.
        db.execute_unprepared("PRAGMA journal_mode=WAL;")
            .await
            .map_err(DbError::from)?;
        db.execute_unprepared("PRAGMA busy_timeout=15000;")
            .await
            .map_err(DbError::from)?;
        db.execute_unprepared("PRAGMA synchronous=NORMAL;")
            .await
            .map_err(DbError::from)?;
        db.execute_unprepared("PRAGMA foreign_keys=ON;")
            .await
            .map_err(DbError::from)?;
    }

    let mut db = db;
    install_db_metrics(&mut db, metrics);

    Ok(db)
}

async fn connect_sqlite_reader_once(
    cfg: &DatabaseConfig,
    normalized_writer_url: &str,
    metrics: SharedDbMetricsRecorder,
) -> Result<DatabaseConnection> {
    let reader_url = sqlite_reader_url(normalized_writer_url);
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

    let mut db = SqlxSqliteConnector::connect(opt)
        .await
        .map_err(|error| redacted_connection_error(&error, &reader_url))?;
    install_db_metrics(&mut db, metrics);

    tracing::info!(
        max_connections,
        "SQLite reader pool connected with query_only pragma"
    );
    Ok(db)
}

fn normalize_database_url(database_url: &str) -> String {
    if database_url == "sqlite::memory:" {
        return database_url.to_string();
    }

    if database_url.starts_with("sqlite://") && !database_url.contains('?') {
        return format!("{database_url}?mode=rwc");
    }

    database_url.to_string()
}

fn sqlite_reader_pool_enabled(normalized_url: &str) -> bool {
    normalized_url.starts_with("sqlite:") && !is_sqlite_memory_url(normalized_url)
}

fn is_sqlite_memory_url(normalized_url: &str) -> bool {
    normalized_url == "sqlite::memory:"
        || normalized_url
            .split_once('?')
            .is_some_and(|(_, query)| query.split('&').any(|param| param == "mode=memory"))
}

fn sqlite_reader_url(normalized_writer_url: &str) -> String {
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

fn install_db_metrics(db: &mut DatabaseConnection, metrics: SharedDbMetricsRecorder) {
    if !metrics.enabled() {
        return;
    }

    db.set_metric_callback(move |info| {
        metrics.record_db_query(&db_query_metric_from_sea_orm(info));
    });
}

fn db_metric_backend_from_sea_orm(backend: sea_orm::DbBackend) -> DbMetricBackend {
    match backend {
        sea_orm::DbBackend::Sqlite => DbMetricBackend::Sqlite,
        sea_orm::DbBackend::MySql => DbMetricBackend::MySql,
        sea_orm::DbBackend::Postgres => DbMetricBackend::Postgres,
        _ => DbMetricBackend::Other,
    }
}

fn db_query_kind_from_sql(sql: &str) -> DbQueryKind {
    match sql
        .trim_start()
        .split_ascii_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase()
        .as_str()
    {
        "SELECT" => DbQueryKind::Select,
        "INSERT" => DbQueryKind::Insert,
        "UPDATE" => DbQueryKind::Update,
        "DELETE" => DbQueryKind::Delete,
        "WITH" => DbQueryKind::With,
        "BEGIN" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" => DbQueryKind::Transaction,
        "CREATE" | "ALTER" | "DROP" | "TRUNCATE" => DbQueryKind::Ddl,
        "PRAGMA" => DbQueryKind::Pragma,
        _ => DbQueryKind::Other,
    }
}

fn db_query_metric_from_sea_orm(info: &sea_orm::metric::Info<'_>) -> DbQueryMetric {
    DbQueryMetric::new(
        db_metric_backend_from_sea_orm(info.statement.db_backend),
        db_query_kind_from_sql(&info.statement.sql),
        info.failed,
        info.elapsed,
    )
}

#[cfg(test)]
mod tests {
    use super::{first_close_error, normalize_database_url};
    use crate::connection::{DatabaseConfig, DatabaseUrl};
    use aster_forge_metrics::{DbQueryKind, NoopDbMetrics};
    use aster_forge_test::temp::SqliteTestDatabase;
    use sea_orm::{ConnectionTrait, DbErr, TransactionTrait};
    use std::sync::Arc;

    #[test]
    fn connection_diagnostics_redact_individual_userinfo_fields() {
        let url = "postgres://private-user:private-password%23@localhost/db";
        for message in [
            "authentication failed for private-user with password private-password#",
            "authentication failed for private-user with password private-password%23",
        ] {
            let error = super::redacted_connection_error(&message, url).to_string();
            assert!(error.contains("authentication failed"), "{error}");
            assert!(error.contains("<redacted>"), "{error}");
            for secret in ["private-user", "private-password#", "private-password%23"] {
                assert!(!error.contains(secret), "{error}");
            }
        }
    }

    #[test]
    fn overlapping_userinfo_is_redacted_without_leaving_a_password_suffix() {
        for (url, message) in [
            ("postgres://admin:admin-secret@localhost/db", "admin-secret"),
            ("postgres://admin-secret:admin@localhost/db", "admin-secret"),
            (
                "postgres://admin%2D:admin-secret@localhost/db",
                "admin-secret",
            ),
            (
                "postgres://admin:admin-secret%23@localhost/db",
                "admin-secret#",
            ),
            (
                "postgres://admin:admin-secret%23@localhost/db",
                "admin-secret%23",
            ),
        ] {
            assert_eq!(
                super::redacted_connection_error(&message, url).to_string(),
                crate::DbError::database_connection("<redacted>").to_string()
            );
        }
    }

    #[test]
    fn empty_connection_url_preserves_the_driver_diagnostic() {
        let message = "driver rejected an empty database URL";
        assert_eq!(
            super::redacted_connection_error(&message, "").to_string(),
            crate::DbError::database_connection(message).to_string()
        );
    }

    #[test]
    fn credentialed_database_url_is_resolved_and_debug_is_redacted() {
        let raw_password = "db#[]{}^+=*@:/?%\u{5bc6}\u{7801}";
        let input = DatabaseUrl::credentials(
            "postgres://db.example:5432/app?sslmode=require",
            Some("app-user".to_string()),
            Some(raw_password.to_string()),
        );

        let resolved = input.resolve().unwrap();
        assert!(resolved.starts_with("postgres://app-user:"));
        assert!(resolved.ends_with("@db.example:5432/app?sslmode=require"));
        assert!(!resolved.contains(raw_password));

        let debug = format!("{input:?}");
        assert_eq!(debug, "DatabaseUrl::Credentials(<redacted>)");
        assert!(!debug.contains(raw_password));
    }

    #[test]
    fn credentialed_database_url_deserializes_without_serializing_secrets() {
        let raw_username = "app-user@example.com";
        let raw_password = "db#[]{}^+=*@:/?%secret";
        let input: DatabaseUrl = serde_json::from_str(&format!(
            r#"{{"base_url":"postgres://db.example:5432/app","username":"{raw_username}","password":"{raw_password}"}}"#,
        ))
        .unwrap();

        assert_eq!(
            input,
            DatabaseUrl::credentials(
                "postgres://db.example:5432/app",
                Some(raw_username.to_string()),
                Some(raw_password.to_string()),
            )
        );

        let serialized = serde_json::to_string(&input).unwrap();
        assert!(serialized.contains("postgres://db.example:5432/app"));
        assert!(!serialized.contains(raw_username));
        assert!(!serialized.contains(raw_password));
        assert!(!serialized.contains("db%23%5B%5D"));
    }

    #[tokio::test]
    async fn invalid_credentialed_database_url_returns_non_retryable_redacted_error() {
        let raw_password = "raw#database-secret";
        let mut config = DatabaseConfig::with_credentials(
            "postgres://existing@db.example/app",
            Some("replacement".to_string()),
            Some(raw_password.to_string()),
        );
        config.retry_count = 10;

        let error = super::connect(&config).await.unwrap_err();
        assert!(matches!(error, crate::DbError::NonRetryable(_)));
        assert!(
            error
                .to_string()
                .contains("must not already include userinfo")
        );
        assert!(!error.to_string().contains(raw_password));
    }

    #[test]
    fn first_close_error_prefers_the_reader_failure() {
        let error = first_close_error(
            Some(Err(DbErr::Custom("reader blew up".to_string()))),
            Err(DbErr::Custom("writer blew up".to_string())),
        )
        .expect_err("both pools failing must surface an error");
        assert!(error.to_string().contains("reader blew up"));

        let error = first_close_error(
            Some(Err(DbErr::Custom("reader blew up".to_string()))),
            Ok(()),
        )
        .expect_err("reader failure must surface even when the writer closes cleanly");
        assert!(error.to_string().contains("reader blew up"));
    }

    #[test]
    fn first_close_error_surfaces_writer_failure_and_clean_runs() {
        let error = first_close_error(
            Some(Ok(())),
            Err(DbErr::Custom("writer blew up".to_string())),
        )
        .expect_err("writer failure must surface when the reader closed cleanly");
        assert!(error.to_string().contains("writer blew up"));

        // Single-handle configurations close only the writer.
        let error = first_close_error(None, Err(DbErr::Custom("writer blew up".to_string())))
            .expect_err("writer failure must surface without a split reader");
        assert!(error.to_string().contains("writer blew up"));

        assert!(first_close_error(Some(Ok(())), Ok(())).is_ok());
        assert!(first_close_error(None, Ok(())).is_ok());
    }

    #[test]
    fn sqlite_urls_without_query_default_to_rwc_mode() {
        assert_eq!(
            normalize_database_url("sqlite:///var/lib/asterdrive/app.db"),
            "sqlite:///var/lib/asterdrive/app.db?mode=rwc"
        );
        assert_eq!(
            normalize_database_url("sqlite://data/asterdrive.db"),
            "sqlite://data/asterdrive.db?mode=rwc"
        );
    }

    #[test]
    fn sqlite_memory_and_existing_queries_are_preserved() {
        assert_eq!(normalize_database_url("sqlite::memory:"), "sqlite::memory:");
        assert_eq!(
            normalize_database_url("sqlite:///var/lib/asterdrive/app.db?mode=ro"),
            "sqlite:///var/lib/asterdrive/app.db?mode=ro"
        );
        assert_eq!(
            normalize_database_url("postgres://user:pass@localhost/asterdrive"),
            "postgres://user:pass@localhost/asterdrive"
        );
    }

    #[test]
    fn sqlite_reader_pool_skips_memory_databases() {
        assert!(!super::sqlite_reader_pool_enabled("sqlite::memory:"));
        assert!(!super::sqlite_reader_pool_enabled(
            "sqlite://memory-test?mode=memory&cache=shared"
        ));
        assert!(super::sqlite_reader_pool_enabled(
            "sqlite:///var/lib/asterdrive/app.db?mode=rwc"
        ));
    }

    #[test]
    fn sqlite_reader_url_forces_read_only_mode() {
        assert_eq!(
            super::sqlite_reader_url("sqlite:///var/lib/asterdrive/app.db?mode=rwc"),
            "sqlite:///var/lib/asterdrive/app.db?mode=ro"
        );
        assert_eq!(
            super::sqlite_reader_url("sqlite:///var/lib/asterdrive/app.db?cache=shared"),
            "sqlite:///var/lib/asterdrive/app.db?mode=ro&cache=shared"
        );
        assert_eq!(
            super::sqlite_reader_url("sqlite:///var/lib/asterdrive/app.db?"),
            "sqlite:///var/lib/asterdrive/app.db?mode=ro"
        );
        assert_eq!(
            super::sqlite_reader_url("sqlite:///var/lib/asterdrive/app.db?&cache=shared"),
            "sqlite:///var/lib/asterdrive/app.db?mode=ro&cache=shared"
        );
        assert_eq!(
            super::sqlite_reader_url("sqlite:///var/lib/asterdrive/app.db?mode=rwc&"),
            "sqlite:///var/lib/asterdrive/app.db?mode=ro"
        );
    }

    #[test]
    fn db_query_kind_from_sql_matches_low_cardinality_labels() {
        assert_eq!(
            super::db_query_kind_from_sql(" SELECT 1"),
            DbQueryKind::Select
        );
        assert_eq!(
            super::db_query_kind_from_sql("insert into users values (1)"),
            DbQueryKind::Insert
        );
        assert_eq!(
            super::db_query_kind_from_sql("UPDATE users SET name = ?"),
            DbQueryKind::Update
        );
        assert_eq!(
            super::db_query_kind_from_sql("delete from users"),
            DbQueryKind::Delete
        );
        assert_eq!(
            super::db_query_kind_from_sql("WITH recent AS (SELECT 1) SELECT * FROM recent"),
            DbQueryKind::With
        );
        assert_eq!(
            super::db_query_kind_from_sql("BEGIN"),
            DbQueryKind::Transaction
        );
        assert_eq!(
            super::db_query_kind_from_sql("CREATE TABLE example (id integer)"),
            DbQueryKind::Ddl
        );
        assert_eq!(
            super::db_query_kind_from_sql("PRAGMA foreign_keys=ON"),
            DbQueryKind::Pragma
        );
        assert_eq!(super::db_query_kind_from_sql("VACUUM"), DbQueryKind::Other);
    }

    #[tokio::test]
    async fn sqlite_connector_accepts_windows_style_urls() {
        let url = format!(
            "sqlite://windows\\sqlite-url-{}?mode=memory&cache=shared",
            uuid::Uuid::new_v4()
        );
        let db = super::connect_with_metrics(
            &DatabaseConfig {
                url: url.into(),
                pool_size: 10,
                retry_count: 3,
            },
            Arc::new(NoopDbMetrics),
        )
        .await
        .expect("sqlite connection should succeed for Windows-style URL");

        db.execute_unprepared("SELECT 1;")
            .await
            .expect("sqlite query should succeed");
    }

    #[tokio::test]
    async fn sqlite_memory_handles_use_single_connection() {
        let cfg = DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 4,
            retry_count: 0,
        };
        let writer = super::connect_with_metrics(&cfg, Arc::new(NoopDbMetrics))
            .await
            .expect("sqlite memory writer should connect");
        let handles =
            super::connect_reader_for_writer_with_metrics(&cfg, writer, Arc::new(NoopDbMetrics))
                .await
                .expect("sqlite memory handles should connect");

        assert!(!handles.sqlite_read_write_split());
        assert_eq!(
            handles.writer().get_database_backend(),
            handles.reader().get_database_backend()
        );

        handles
            .close()
            .await
            .expect("single sqlite handles should close");
    }

    #[tokio::test]
    async fn sqlite_reader_pool_is_query_only() {
        let database = SqliteTestDatabase::new("reader-pool");
        let cfg = DatabaseConfig {
            url: database.url().into(),
            pool_size: 4,
            retry_count: 0,
        };
        let writer = super::connect_with_metrics(&cfg, Arc::new(NoopDbMetrics))
            .await
            .expect("sqlite writer should connect");
        let handles =
            super::connect_reader_for_writer_with_metrics(&cfg, writer, Arc::new(NoopDbMetrics))
                .await
                .expect("sqlite handles should connect");
        assert!(handles.sqlite_read_write_split());

        handles
            .writer()
            .execute_unprepared("CREATE TABLE reader_guard (id INTEGER PRIMARY KEY);")
            .await
            .expect("writer should create table");

        let write_result = handles
            .reader()
            .execute_unprepared("INSERT INTO reader_guard (id) VALUES (1);")
            .await;
        assert!(write_result.is_err(), "reader pool must reject writes");

        handles
            .close()
            .await
            .expect("split sqlite handles should close");
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "holds a raw writer transaction to prove reader-pool independence"
    )]
    #[tokio::test]
    async fn sqlite_reader_pool_reads_while_writer_connection_is_busy() {
        let database = SqliteTestDatabase::new("reader-writer-split");
        let cfg = DatabaseConfig {
            url: database.url().into(),
            pool_size: 4,
            retry_count: 0,
        };
        let writer = super::connect_with_metrics(&cfg, Arc::new(NoopDbMetrics))
            .await
            .expect("sqlite writer should connect");
        let handles =
            super::connect_reader_for_writer_with_metrics(&cfg, writer, Arc::new(NoopDbMetrics))
                .await
                .expect("sqlite handles should connect");
        assert!(handles.sqlite_read_write_split());

        handles
            .writer()
            .execute_unprepared("CREATE TABLE split_guard (id INTEGER PRIMARY KEY, name TEXT);")
            .await
            .expect("writer should create table");
        handles
            .writer()
            .execute_unprepared("INSERT INTO split_guard (id, name) VALUES (1, 'ready');")
            .await
            .expect("writer should seed row");

        let txn = handles
            .writer()
            .begin()
            .await
            .expect("writer transaction should begin");
        txn.execute_unprepared("UPDATE split_guard SET name = 'held' WHERE id = 1;")
            .await
            .expect("writer transaction should hold a write lock");

        let read = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            handles
                .reader()
                .query_one_raw(sea_orm::Statement::from_string(
                    sea_orm::DbBackend::Sqlite,
                    "SELECT name FROM split_guard WHERE id = 1",
                ))
                .await
        })
        .await
        .expect("reader should not wait on the writer pool queue")
        .expect("reader query should succeed")
        .expect("reader query should return row");
        let name: String = read
            .try_get_by_index(0)
            .expect("reader query should decode name");
        assert_eq!(name, "ready");

        txn.rollback()
            .await
            .expect("writer transaction should roll back");

        handles
            .close()
            .await
            .expect("split sqlite handles should close after reader query");
    }
}
