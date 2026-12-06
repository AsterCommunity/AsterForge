//! Database connection helpers and `SQLite` reader/writer pool setup.
//!
//! The module wraps `SeaORM` connection creation with retry behavior, optional metrics callbacks, and
//! SQLite-specific pooling rules. `SQLite` writer connections are constrained so transaction
//! serialization is explicit, while read-only handles can still be split out when the URL supports
//! it.

use crate::metrics::{
    DbMetricBackend, DbMetricsRecorder, DbQueryKind, DbQueryMetric, SharedDbMetricsRecorder,
};
use crate::{DbError, Result, retry};
use sea_orm::{ConnectOptions, ConnectionTrait, DatabaseBackend, DatabaseConnection};

// The split `SQLite` reader pool, which needs the `SQLite` driver.
#[cfg(feature = "sqlite")]
mod sqlite;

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

/// The default [`DatabaseConfig::pool_size`] and [`DatabaseConfigInput::pool_size`].
pub const DEFAULT_POOL_SIZE: u32 = 10;

/// The default [`DatabaseConfig::retry_count`] and [`DatabaseConfigInput::retry_count`].
pub const DEFAULT_RETRY_COUNT: u32 = 3;

/// Database connection configuration: what [`Database::connect`] opens. The URL is always set;
/// a product's `[database]` section is a [`DatabaseConfigInput`] that
/// [`DatabaseConfigInput::resolve`] turns into this.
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
    /// A config for `url` with [`DEFAULT_POOL_SIZE`] and [`DEFAULT_RETRY_COUNT`].
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: DatabaseUrl::Url(url.into()),
            pool_size: DEFAULT_POOL_SIZE,
            retry_count: DEFAULT_RETRY_COUNT,
        }
    }

    /// Checks the configuration without connecting. [`Database::connect`]'s `open` runs this
    /// first, so a bad configuration fails before any retry loop.
    ///
    /// # Errors
    ///
    /// Returns a non-retryable error when the URL is empty or its credentials cannot be
    /// combined with the base URL, or when `pool_size` is zero,
    /// [`DbError::UnsupportedUrlScheme`] when the URL is not a `sqlite:`, `postgres://`,
    /// `postgresql://` or `mysql://` URL, and [`DbError::BackendNotCompiled`] when this build
    /// does not compile the backend the URL names (features `sqlite`, `postgres`, `mysql`).
    pub fn validate(&self) -> Result<()> {
        validate_url(&self.url)?;
        validate_pool_size(self.pool_size)
    }

    /// A config from a base URL and raw credentials, with [`DEFAULT_POOL_SIZE`] and
    /// [`DEFAULT_RETRY_COUNT`].
    pub fn with_credentials(
        base_url: impl Into<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        Self {
            url: DatabaseUrl::credentials(base_url, username, password),
            pool_size: DEFAULT_POOL_SIZE,
            retry_count: DEFAULT_RETRY_COUNT,
        }
    }
}

/// A product's `[database]` configuration section as it deserializes: every field may be
/// omitted, and the URL's default belongs to the product (each has its own `SQLite` path), so a
/// section without `url` leaves it `None`. [`Self::resolve`] supplies the product's default and
/// returns the [`DatabaseConfig`] to connect with; nothing else consumes the input.
///
/// ```
/// let input: aster_forge_db::DatabaseConfigInput = serde_json::from_str(r#"{"pool_size": 20}"#)?;
/// let config = input.resolve("sqlite://data/product.db?mode=rwc")?;
/// assert_eq!(config.url.as_url(), Some("sqlite://data/product.db?mode=rwc"));
/// assert_eq!(config.pool_size, 20);
/// assert_eq!(config.retry_count, aster_forge_db::DEFAULT_RETRY_COUNT);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct DatabaseConfigInput {
    /// The database URL; `None` takes the product's default in [`Self::resolve`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<DatabaseUrl>,
    /// Maximum pool size for non-SQLite connections and `SQLite` reader pools.
    pub pool_size: u32,
    /// Number of retries for connection establishment.
    pub retry_count: u32,
}

impl Default for DatabaseConfigInput {
    /// No URL, [`DEFAULT_POOL_SIZE`] and [`DEFAULT_RETRY_COUNT`].
    fn default() -> Self {
        Self {
            url: None,
            pool_size: DEFAULT_POOL_SIZE,
            retry_count: DEFAULT_RETRY_COUNT,
        }
    }
}

impl DatabaseConfigInput {
    /// Checks what the section states: a URL, when given, is not empty, has a supported scheme
    /// and its credentials combine with the base URL; `pool_size` is at least 1. A missing URL is valid here:
    /// [`Self::resolve`] supplies the product's default. `aster_forge_config`'s `db` feature runs
    /// this when the configuration loads.
    ///
    /// # Errors
    ///
    /// The non-retryable error [`DatabaseConfig::validate`] returns for the same problem.
    pub fn validate(&self) -> Result<()> {
        if let Some(url) = &self.url {
            validate_url(url)?;
        }
        validate_pool_size(self.pool_size)
    }

    /// The [`DatabaseConfig`] to connect with: the section's URL, or `default_url` when it has
    /// none, validated ([`DatabaseConfig::validate`]), so a bad default fails here too.
    ///
    /// # Errors
    ///
    /// The non-retryable error of [`DatabaseConfig::validate`].
    pub fn resolve(self, default_url: impl Into<DatabaseUrl>) -> Result<DatabaseConfig> {
        let config = DatabaseConfig {
            url: self.url.unwrap_or_else(|| default_url.into()),
            pool_size: self.pool_size,
            retry_count: self.retry_count,
        };
        config.validate()?;
        Ok(config)
    }
}

fn validate_url(url: &DatabaseUrl) -> Result<()> {
    let url = url.resolve()?;
    if url.trim().is_empty() {
        return Err(DbError::non_retryable(
            "invalid database connection configuration: the database URL is empty",
        ));
    }
    require_supported_scheme(&url)
}

/// A URL scheme Forge connects to, the backend it names and the feature that compiles that
/// backend's driver.
struct Scheme {
    name: &'static str,
    backend: DatabaseBackend,
    feature: &'static str,
    compiled: bool,
}

impl Scheme {
    const fn new(
        name: &'static str,
        backend: DatabaseBackend,
        feature: &'static str,
        compiled: bool,
    ) -> Self {
        Self {
            name,
            backend,
            feature,
            compiled,
        }
    }
}

/// The schemes Forge connects to. `SQLite` URLs may omit the `//` (`sqlite::memory:`,
/// `sqlite:data.db`); like the URL parser, the comparison ignores ASCII case. `mysql` is `MySQL`
/// only: `mariadb://` is not a supported scheme (#174).
const SCHEMES: [Scheme; 4] = [
    Scheme::new(
        "sqlite",
        DatabaseBackend::Sqlite,
        "sqlite",
        cfg!(feature = "sqlite"),
    ),
    Scheme::new(
        "postgres",
        DatabaseBackend::Postgres,
        "postgres",
        cfg!(feature = "postgres"),
    ),
    Scheme::new(
        "postgresql",
        DatabaseBackend::Postgres,
        "postgres",
        cfg!(feature = "postgres"),
    ),
    Scheme::new(
        "mysql",
        DatabaseBackend::MySql,
        "mysql",
        cfg!(feature = "mysql"),
    ),
];

/// Rejects, before any connection, a URL whose scheme names no supported backend, such as
/// `mariadb://` (#174, #278), and a URL whose backend this build does not compile (#293), naming
/// the feature: `SeaORM` has no driver for either and would fail on every connection retry.
fn require_supported_scheme(url: &str) -> Result<()> {
    let url = url.trim_start();
    let scheme = url.split_once(':').and_then(|(scheme, _)| {
        SCHEMES
            .iter()
            .find(|supported| scheme.eq_ignore_ascii_case(supported.name))
    });
    match scheme {
        Some(scheme) if scheme.compiled => Ok(()),
        Some(scheme) => Err(DbError::BackendNotCompiled {
            backend: scheme.backend,
            feature: scheme.feature,
        }),
        None => {
            // Only a `scheme://` prefix is echoed: before a bare `:` there may be a username.
            let scheme = url
                .split_once("://")
                .map(|(scheme, _)| scheme)
                .filter(|scheme| is_url_scheme(scheme))
                .map(str::to_string);
            Err(DbError::UnsupportedUrlScheme { scheme })
        }
    }
}

/// RFC 3986 scheme syntax: `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`.
fn is_url_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn validate_pool_size(pool_size: u32) -> Result<()> {
    if pool_size == 0 {
        return Err(DbError::non_retryable(
            "invalid database connection configuration: pool_size must be at least 1",
        ));
    }
    Ok(())
}

/// Entry point for opening database handles.
///
/// ```no_run
/// # async fn example(
/// #     config: &aster_forge_db::DatabaseConfig,
/// #     recorder: aster_forge_db::SharedDbMetricsRecorder,
/// # ) -> aster_forge_db::Result<()> {
/// let mut db = aster_forge_db::Database::connect(config)
///     .metrics(recorder)
///     .open()
///     .await?;
/// // ... run migrations on db.writer() ...
/// db.attach_reader().await?;
/// db.record_pool_metrics("main");
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct Database;

impl Database {
    /// Starts opening a database from `config`. Without [`DatabaseOpen::metrics`] the handles
    /// record no database metrics.
    #[must_use = "call .open().await to connect"]
    pub fn connect(config: &DatabaseConfig) -> DatabaseOpen {
        DatabaseOpen {
            config: config.clone(),
            metrics: None,
        }
    }
}

/// Builder returned by [`Database::connect`].
#[derive(Clone)]
#[must_use = "call .open().await to connect"]
pub struct DatabaseOpen {
    config: DatabaseConfig,
    metrics: Option<SharedDbMetricsRecorder>,
}

impl DatabaseOpen {
    /// Records every query, and later pool snapshots, through `recorder`. The handles keep it, so
    /// [`DbHandles::attach_reader`] and [`DbHandles::record_pool_metrics`] use it too.
    pub fn metrics(mut self, recorder: SharedDbMetricsRecorder) -> Self {
        self.metrics = Some(recorder);
        self
    }

    /// Validates the configuration, then connects the writer with the configured retries.
    ///
    /// The reader is the writer until [`DbHandles::attach_reader`] runs, which a product calls
    /// after its migrations: a split `SQLite` reader is read-only and cannot open before the
    /// database file and schema exist.
    ///
    /// # Errors
    ///
    /// Returns a non-retryable error for an invalid configuration
    /// ([`DatabaseConfig::validate`]), or the connection error once retries are exhausted.
    pub async fn open(self) -> Result<DbHandles> {
        self.config.validate()?;
        let url = self.config.url.resolve()?;
        require_tls_backend(&url)?;
        let retry_config = retry::RetryConfig {
            max_retries: self.config.retry_count,
            ..retry::RetryConfig::connection()
        };
        let metrics = self.metrics;
        let config = self.config;
        let writer = retry::with_retry(&retry_config, || {
            Box::pin(connect_once(&config, &url, metrics.clone()))
        })
        .await?;
        Ok(DbHandles {
            reader: writer.clone(),
            writer,
            sqlite_read_write_split: false,
            reader_attached: false,
            config: Some(config),
            metrics,
        })
    }
}

/// Writer and reader database handles, with the metrics recorder they were opened with.
#[derive(Clone)]
pub struct DbHandles {
    writer: DatabaseConnection,
    reader: DatabaseConnection,
    sqlite_read_write_split: bool,
    reader_attached: bool,
    #[cfg_attr(
        not(feature = "sqlite"),
        expect(
            dead_code,
            reason = "only the SQLite reader pool connects from the configuration"
        )
    )]
    config: Option<DatabaseConfig>,
    metrics: Option<SharedDbMetricsRecorder>,
}

impl std::fmt::Debug for DbHandles {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DbHandles")
            .field("backend", &self.writer.get_database_backend())
            .field("sqlite_read_write_split", &self.sqlite_read_write_split)
            .field("reader_attached", &self.reader_attached)
            .field("metrics", &self.metrics.is_some())
            .finish_non_exhaustive()
    }
}

impl DbHandles {
    /// Connects the reader once the writer's migrations have run.
    ///
    /// For a file-backed `SQLite` URL this opens a separate read-only (`query_only`) pool of up
    /// to `pool_size` connections; the writer stays a single connection. Other backends, and
    /// in-memory `SQLite`, keep reading through the writer. The reader records through the same
    /// metrics recorder as the writer.
    ///
    /// # Errors
    ///
    /// Returns a non-retryable error when the reader is already attached, or the connection
    /// error once retries are exhausted.
    pub async fn attach_reader(&mut self) -> Result<()> {
        if self.reader_attached {
            return Err(DbError::non_retryable(
                "the database reader is already attached",
            ));
        }
        if let Some(reader) = connect_split_reader(self).await? {
            self.reader = reader;
            self.sqlite_read_write_split = true;
        }
        self.reader_attached = true;
        Ok(())
    }

    /// Reads native pool state without SQL, network access or fictitious reader pools, and
    /// reports it to the recorder these handles were opened with. Without a recorder (opened
    /// without [`DatabaseOpen::metrics`], or built by [`Self::single`]) this does nothing.
    /// The caller supplies an application-unique, static pool identity (for example
    /// "main" or "audit"); the emitted pool names are "main.writer" / "main.reader".
    /// Never derive identity from connection URLs, credentials, tenants or runtime IDs.
    pub fn record_pool_metrics(&self, identity: &'static str) {
        #[cfg_attr(
            not(any(feature = "sqlite", feature = "postgres", feature = "mysql")),
            expect(
                unused_macros,
                unused_variables,
                reason = "a build without a backend has no native pool to sample"
            )
        )]
        fn record(db: &DatabaseConnection, name: &str, metrics: &dyn DbMetricsRecorder) {
            macro_rules! snapshot {
                ($pool:expr) => {{
                    let pool = $pool;
                    let idle = u32::try_from(pool.num_idle()).unwrap_or(u32::MAX);
                    metrics.record_db_pool(&crate::metrics::DbPoolMetric {
                        pool: name,
                        idle,
                        used: pool.size().saturating_sub(idle),
                        max: Some(pool.options().get_max_connections()),
                    });
                }};
            }
            // Only the compiled backends have pool variants (#293); other transports (a
            // disconnected handle, SeaORM's mock and proxy connections) have no native SQLx pool.
            #[cfg(feature = "postgres")]
            if let sea_orm::DatabaseConnectionType::SqlxPostgresPoolConnection(_) = &db.inner {
                snapshot!(db.get_postgres_connection_pool());
            }
            #[cfg(feature = "mysql")]
            if let sea_orm::DatabaseConnectionType::SqlxMySqlPoolConnection(_) = &db.inner {
                snapshot!(db.get_mysql_connection_pool());
            }
            #[cfg(feature = "sqlite")]
            if let sea_orm::DatabaseConnectionType::SqlxSqlitePoolConnection(_) = &db.inner {
                snapshot!(db.get_sqlite_connection_pool());
            }
        }
        let Some(metrics) = self.metrics.as_deref() else {
            return;
        };
        record(&self.writer, &format!("{identity}.writer"), metrics);
        if self.sqlite_read_write_split {
            record(&self.reader, &format!("{identity}.reader"), metrics);
        }
    }

    /// Wraps an existing connection as both writer and reader, with no metrics recorder.
    /// [`Self::attach_reader`] keeps reading through it.
    #[must_use]
    pub fn single(db: DatabaseConnection) -> Self {
        Self {
            writer: db.clone(),
            reader: db,
            sqlite_read_write_split: false,
            reader_attached: false,
            config: None,
            metrics: None,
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

/// The separate reader pool of a file-backed `SQLite` database, or `None` when `handles` keep
/// reading through the writer.
#[cfg_attr(
    not(feature = "sqlite"),
    expect(
        clippy::unused_async,
        unused_variables,
        reason = "only the SQLite reader pool connects; keep one attach path in every build"
    )
)]
async fn connect_split_reader(handles: &DbHandles) -> Result<Option<DatabaseConnection>> {
    #[cfg(feature = "sqlite")]
    if let Some(config) = &handles.config {
        return sqlite::connect_reader(config, handles.metrics.as_ref()).await;
    }
    Ok(None)
}

/// Pings `db`, the primitive behind the standard database health check
/// (`aster_forge_runtime`'s `db` feature registers it as a runtime component).
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn ping_database(db: &DatabaseConnection) -> Result<()> {
    aster_forge_logging::debug!("pinging database health check");
    db.ping().await.map_err(DbError::from)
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

/// Whether the URL makes TLS mandatory: `require`, `verify-ca` or `verify-full` on `PostgreSQL`,
/// `REQUIRED`, `VERIFY_CA` or `VERIFY_IDENTITY` on `MySQL`. Like sqlx, both backends read the mode
/// from `sslmode` or `ssl-mode` (values case-insensitive), and the last one in the query wins.
/// `prefer`/`PREFERRED` fall back to plaintext, so they don't.
fn url_requires_tls(database_url: &str) -> bool {
    let Ok(url) = url::Url::parse(database_url) else {
        return false;
    };
    if !matches!(url.scheme(), "postgres" | "postgresql" | "mysql") {
        return false;
    }
    url.query_pairs()
        .filter(|(name, _)| name == "sslmode" || name == "ssl-mode")
        .last()
        .is_some_and(|(_, mode)| {
            matches!(
                mode.to_ascii_lowercase().replace('_', "-").as_str(),
                "require" | "required" | "verify-ca" | "verify-full" | "verify-identity"
            )
        })
}

/// A URL that requires TLS fails before any connection in a build without a TLS backend, naming
/// the feature to enable (RFC 0003 rule 4), instead of a driver error on every retry.
fn require_tls_backend(database_url: &str) -> Result<()> {
    if cfg!(any(
        feature = "rustls-aws-lc-rs",
        feature = "rustls-ring",
        feature = "native-tls"
    )) || !url_requires_tls(database_url)
    {
        return Ok(());
    }
    Err(DbError::Tls(aster_forge_tls::TlsNotCompiled {
        krate: "aster_forge_db",
        what: "a database URL with `sslmode=require` or `ssl-mode=REQUIRED` (or stricter)",
    }))
}

async fn connect_once(
    cfg: &DatabaseConfig,
    database_url: &str,
    metrics: Option<SharedDbMetricsRecorder>,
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
    // Without the `sqlite` feature a `sqlite:` URL never gets here: validation refused it.
    #[cfg(feature = "sqlite")]
    let db = if is_sqlite {
        sea_orm::SqlxSqliteConnector::connect(opt).await
    } else {
        sea_orm::Database::connect(opt).await
    };
    #[cfg(not(feature = "sqlite"))]
    let db = sea_orm::Database::connect(opt).await;
    let db = db.map_err(|error| redacted_connection_error(&error, &url))?;

    let backend = db.get_database_backend();
    aster_forge_logging::info!(backend = ?backend, "database connected");

    if is_sqlite {
        aster_forge_logging::info!(max_connections, "applying SQLite PRAGMA optimizations");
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

/// Spells the URL the way the `SQLite` checks below and in [`connect_once`] expect: without
/// leading whitespace and with a lowercase `sqlite:` scheme, which validation accepts in any case
/// ([`require_supported_scheme`]); a file URL without a query gets `mode=rwc`.
fn normalize_database_url(database_url: &str) -> String {
    let database_url = database_url.trim_start();
    let database_url = match database_url.split_at_checked(SQLITE_SCHEME.len()) {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case(SQLITE_SCHEME) => {
            format!("{SQLITE_SCHEME}{rest}")
        }
        _ => database_url.to_string(),
    };
    if database_url == "sqlite::memory:" {
        return database_url;
    }

    if database_url.starts_with("sqlite://") && !database_url.contains('?') {
        return format!("{database_url}?mode=rwc");
    }

    database_url
}

const SQLITE_SCHEME: &str = "sqlite:";

fn install_db_metrics(db: &mut DatabaseConnection, metrics: Option<SharedDbMetricsRecorder>) {
    let Some(metrics) = metrics.filter(|metrics| metrics.enabled()) else {
        return;
    };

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
    use crate::connection::{DatabaseConfig, DatabaseConfigInput, DatabaseUrl};
    use crate::metrics::DbQueryKind;
    #[cfg(feature = "sqlite")]
    use aster_forge_test::temp::SqliteTestDatabase;
    use sea_orm::DbErr;
    #[cfg(feature = "sqlite")]
    use sea_orm::{ConnectionTrait, TransactionTrait};

    /// The TLS modes that make TLS mandatory, on both sides of the line, case-insensitively.
    #[test]
    fn urls_that_require_tls_are_recognized() {
        for url in [
            "postgres://db.example/app?sslmode=require",
            "postgresql://db.example/app?application_name=x&sslmode=verify-full",
            "postgres://db.example/app?sslmode=VERIFY-CA",
            "mysql://db.example/app?ssl-mode=REQUIRED",
            "mysql://db.example/app?ssl-mode=verify_identity",
            // sqlx reads both names on both backends, and the last mode wins.
            "postgres://db.example/app?ssl-mode=require",
            "mysql://db.example/app?sslmode=REQUIRED",
            "postgres://db.example/app?sslmode=disable&sslmode=require",
        ] {
            assert!(super::url_requires_tls(url), "{url}");
        }
        for url in [
            "postgres://db.example/app",
            "postgres://db.example/app?sslmode=prefer",
            "postgres://db.example/app?sslmode=disable",
            "mysql://db.example/app?ssl-mode=PREFERRED",
            "postgres://db.example/app?sslmode=require&sslmode=disable",
            "mysql://db.example/app?ssl-mode=REQUIRED&sslmode=PREFERRED",
            "sqlite://data.db?sslmode=require",
            "not a url",
        ] {
            assert!(!super::url_requires_tls(url), "{url}");
        }
    }

    /// Without a backend, a URL that requires TLS fails before any connection with the shared
    /// error; with one, the check passes it to the driver.
    #[test]
    fn a_url_requiring_tls_needs_a_backend() {
        let result = super::require_tls_backend("postgres://db.example/app?sslmode=require");
        if cfg!(any(
            feature = "rustls-aws-lc-rs",
            feature = "rustls-ring",
            feature = "native-tls"
        )) {
            assert!(result.is_ok());
        } else {
            let error = result.expect_err("no TLS backend");
            assert_eq!(
                error.to_string(),
                "the database URL requires TLS, which this build lacks"
            );
            let source = std::error::Error::source(&error)
                .expect("the shared error")
                .to_string();
            assert!(source.contains("aster_forge_db"), "{source}");
            assert!(source.contains("`rustls-aws-lc-rs`"), "{source}");
            assert!(!error.is_retryable());
        }
        assert!(super::require_tls_backend("postgres://db.example/app").is_ok());
    }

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

    /// Every constructor and the input's `serde` default share one pool and retry default
    /// (#197: the pool default is 10, as in the products).
    // Resolves a `SQLite` default.
    #[cfg(feature = "sqlite")]
    #[test]
    fn defaults_are_shared() {
        let configs = [
            DatabaseConfig::new("sqlite::memory:"),
            DatabaseConfig::with_credentials("postgres://db.example/app", None, None),
            DatabaseConfigInput::default()
                .resolve("sqlite::memory:")
                .unwrap(),
            serde_json::from_str::<DatabaseConfigInput>("{}")
                .unwrap()
                .resolve("sqlite::memory:")
                .unwrap(),
        ];
        for config in &configs {
            assert_eq!(
                (config.pool_size, config.retry_count),
                (10, 3),
                "{config:?}"
            );
        }
        assert_eq!(DatabaseConfigInput::default().url, None);
    }

    /// A section's URL wins over the product default; without one the default is taken. A
    /// partial section keeps the other defaults, and credentials are never serialized.
    // Resolves a `PostgreSQL` URL and a `SQLite` default.
    #[cfg(all(feature = "sqlite", feature = "postgres"))]
    #[test]
    fn resolve_takes_the_section_url_or_the_default() {
        let input: DatabaseConfigInput = serde_json::from_str(
            r#"{"url": {"base_url": "postgres://db.example/app", "username": "u", "password": "p"},
                "pool_size": 20}"#,
        )
        .unwrap();
        let written = serde_json::to_string(&input).unwrap();
        assert!(
            !written.contains("\"p\""),
            "credentials are never written: {written}"
        );
        let config = input.resolve("sqlite::memory:").unwrap();
        assert_eq!(
            config.url,
            DatabaseUrl::credentials(
                "postgres://db.example/app",
                Some("u".to_owned()),
                Some("p".to_owned()),
            )
        );
        assert_eq!((config.pool_size, config.retry_count), (20, 3));
        let defaulted = serde_json::from_str::<DatabaseConfigInput>(r#"{"retry_count": 0}"#)
            .unwrap()
            .resolve("sqlite://data/product.db?mode=rwc")
            .unwrap();
        assert_eq!(
            defaulted.url.as_url(),
            Some("sqlite://data/product.db?mode=rwc")
        );
        assert_eq!(defaulted.retry_count, 0);
    }

    /// The input allows a missing URL; an empty one, an empty default and a zero pool fail both
    /// the input's and the resolved config's validation.
    // Resolves a `SQLite` default.
    #[cfg(feature = "sqlite")]
    #[test]
    fn validation_of_the_input_and_the_resolved_config() {
        DatabaseConfigInput::default().validate().unwrap();
        let empty = DatabaseConfigInput {
            url: Some(DatabaseUrl::Url(" ".to_owned())),
            ..DatabaseConfigInput::default()
        };
        assert!(
            empty
                .validate()
                .unwrap_err()
                .to_string()
                .contains("the database URL is empty")
        );
        assert!(
            !empty
                .clone()
                .resolve("sqlite::memory:")
                .unwrap_err()
                .is_retryable()
        );
        let empty_default = DatabaseConfigInput::default().resolve("").unwrap_err();
        assert!(
            empty_default
                .to_string()
                .contains("the database URL is empty"),
            "{empty_default}"
        );
        let zero_pool = DatabaseConfigInput {
            pool_size: 0,
            ..DatabaseConfigInput::default()
        };
        assert!(
            zero_pool
                .validate()
                .unwrap_err()
                .to_string()
                .contains("pool_size")
        );
        assert!(
            zero_pool
                .resolve("sqlite::memory:")
                .unwrap_err()
                .to_string()
                .contains("pool_size")
        );
    }

    /// The supported schemes in any ASCII case, `SQLite` with or without `//`, with the backend
    /// each names and whether this build compiles it.
    const SUPPORTED_URLS: [(&str, sea_orm::DatabaseBackend, &str, bool); 9] = {
        use sea_orm::DatabaseBackend::{MySql, Postgres, Sqlite};
        let sqlite = cfg!(feature = "sqlite");
        let postgres = cfg!(feature = "postgres");
        let mysql = cfg!(feature = "mysql");
        [
            ("sqlite::memory:", Sqlite, "sqlite", sqlite),
            ("sqlite:data.db", Sqlite, "sqlite", sqlite),
            (
                "sqlite://data/product.db?mode=rwc",
                Sqlite,
                "sqlite",
                sqlite,
            ),
            ("SQLite://data.db", Sqlite, "sqlite", sqlite),
            ("postgres://db.example/app", Postgres, "postgres", postgres),
            (
                "postgresql://db.example/app",
                Postgres,
                "postgres",
                postgres,
            ),
            ("mysql://db.example/app", MySql, "mysql", mysql),
            ("MySQL://db.example/app", MySql, "mysql", mysql),
            (" mysql://db.example/app", MySql, "mysql", mysql),
        ]
    };

    /// Supported schemes of the compiled backends pass validation.
    #[test]
    fn supported_schemes_of_compiled_backends_pass_validation() {
        for (url, ..) in SUPPORTED_URLS
            .into_iter()
            .filter(|(.., compiled)| *compiled)
        {
            DatabaseConfig::new(url).validate().unwrap_or_else(|error| {
                panic!("{url}: {error}");
            });
        }
    }

    /// A supported scheme whose backend this build does not compile fails validation with
    /// `BackendNotCompiled` naming the backend and its feature, at config load (the input), at
    /// resolve and at open, before any connection and without a retry (#293). Every build runs
    /// it: a build with all three backends refuses nothing, one without any refuses every URL.
    #[tokio::test]
    async fn uncompiled_backends_are_refused_before_connecting() {
        for (url, backend, feature, compiled) in SUPPORTED_URLS {
            let input = DatabaseConfigInput {
                url: Some(DatabaseUrl::from(url)),
                ..DatabaseConfigInput::default()
            };
            if compiled {
                input
                    .validate()
                    .unwrap_or_else(|error| panic!("{url}: {error}"));
                continue;
            }
            let expected = |error: &crate::DbError| {
                matches!(
                    error,
                    crate::DbError::BackendNotCompiled { backend: got, feature: named }
                        if *got == backend && *named == feature
                )
            };
            let error = input.validate().unwrap_err();
            assert!(expected(&error), "{url}: {error:?}");
            let error = input.resolve("unused").unwrap_err();
            assert!(expected(&error), "{url}: {error:?}");
            let config = DatabaseConfig {
                retry_count: 10,
                ..DatabaseConfig::new(url)
            };
            let started = std::time::Instant::now();
            let error = super::Database::connect(&config).open().await.unwrap_err();
            assert!(started.elapsed() < std::time::Duration::from_secs(1));
            assert!(expected(&error), "{url}: {error:?}");
            assert!(!error.is_retryable());
            let message = error.to_string();
            assert!(
                message.contains(&format!(
                    "enable the `{feature}` feature of aster_forge_db_migration"
                )),
                "{message}"
            );
        }
        assert_eq!(
            crate::DbError::BackendNotCompiled {
                backend: sea_orm::DatabaseBackend::Postgres,
                feature: "postgres",
            }
            .to_string(),
            "the database URL names Postgres, which this build does not compile: enable the \
             `postgres` feature of aster_forge_db_migration (or of aster_forge_db when the \
             product does not depend on aster_forge_db_migration)"
        );
    }

    /// `mariadb://` and any other unsupported scheme fail validation with the structured error,
    /// at config load (the input), at resolve and at open, before any connection and without a
    /// retry; the scheme is echoed only from a `scheme://` prefix, never a possible username.
    #[tokio::test]
    async fn unsupported_schemes_are_rejected_before_connecting() {
        for (url, scheme) in [
            DatabaseUrl::from("mariadb://user:secret@db.example/app"),
            DatabaseUrl::from("MariaDB://db.example/app"),
            DatabaseUrl::credentials(
                "mariadb://db.example/app",
                Some("user".to_owned()),
                Some("secret".to_owned()),
            ),
            DatabaseUrl::from("mssql://db.example/app"),
            DatabaseUrl::from("data.db"),
            DatabaseUrl::from("user:secret@db.example/app"),
            DatabaseUrl::from("user:secret@db.example/app?next=https://example.com"),
        ]
        .into_iter()
        .zip([
            Some("mariadb"),
            Some("MariaDB"),
            Some("mariadb"),
            Some("mssql"),
            None,
            None,
            None,
        ]) {
            let expected = |error: &crate::DbError| {
                matches!(
                    error,
                    crate::DbError::UnsupportedUrlScheme { scheme: got }
                        if got.as_deref() == scheme
                )
            };
            let input = DatabaseConfigInput {
                url: Some(url.clone()),
                ..DatabaseConfigInput::default()
            };
            let error = input.validate().unwrap_err();
            assert!(expected(&error), "{url:?}: {error:?}");
            let error = input.resolve("sqlite::memory:").unwrap_err();
            assert!(expected(&error), "{url:?}: {error:?}");
            let config = DatabaseConfig {
                url: url.clone(),
                pool_size: 1,
                retry_count: 10,
            };
            let started = std::time::Instant::now();
            let error = super::Database::connect(&config).open().await.unwrap_err();
            assert!(started.elapsed() < std::time::Duration::from_secs(1));
            assert!(expected(&error), "{url:?}: {error:?}");
            assert!(!error.is_retryable());
            let message = error.to_string();
            assert!(!message.contains("secret"), "{message}");
            assert!(!message.contains("user"), "{message}");
            assert!(message.contains("`mysql://`"), "{message}");
        }
        assert_eq!(
            crate::DbError::UnsupportedUrlScheme {
                scheme: Some("mariadb".to_owned())
            }
            .to_string(),
            "unsupported database URL scheme `mariadb`: use a `sqlite:`, `postgres://`, \
             `postgresql://` or `mysql://` URL"
        );
        assert_eq!(
            crate::DbError::UnsupportedUrlScheme { scheme: None }.to_string(),
            "unsupported database URL scheme (none): use a `sqlite:`, `postgres://`, \
             `postgresql://` or `mysql://` URL"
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

        let error = super::Database::connect(&config).open().await.unwrap_err();
        assert!(matches!(error, crate::DbError::NonRetryable(_)));
        assert!(
            error
                .to_string()
                .contains("must not already include userinfo")
        );
        assert!(!error.to_string().contains(raw_password));
    }

    /// Pool name, idle, used and maximum.
    type PoolSample = (String, u32, u32, Option<u32>);

    #[derive(Default)]
    struct PoolCapture(std::sync::Mutex<Vec<PoolSample>>);
    impl crate::DbMetricsRecorder for PoolCapture {
        fn enabled(&self) -> bool {
            true
        }
        fn record_db_query(&self, _: &crate::DbQueryMetric) {}
        fn record_db_pool(&self, pool: &crate::DbPoolMetric<'_>) {
            self.0
                .lock()
                .unwrap()
                .push((pool.pool.to_owned(), pool.idle, pool.used, pool.max));
        }
    }

    /// Handles over a hand-built connection with a recorder, which `open` cannot produce for a
    /// disconnected or lazy pool.
    fn handles_with_recorder(
        db: sea_orm::DatabaseConnection,
        recorder: &std::sync::Arc<PoolCapture>,
    ) -> super::DbHandles {
        let mut handles = super::DbHandles::single(db);
        handles.metrics = Some(recorder.clone());
        handles
    }

    #[test]
    fn disconnected_handles_emit_no_fictitious_zero_pool() {
        let recorder = std::sync::Arc::new(PoolCapture::default());
        handles_with_recorder(sea_orm::DatabaseConnection::default(), &recorder)
            .record_pool_metrics("main");
        assert_eq!(*recorder.0.lock().unwrap(), vec![]);
    }

    #[cfg(all(feature = "postgres", feature = "mysql"))]
    #[tokio::test]
    async fn lazy_postgres_and_mysql_pools_are_sampled_without_connecting() {
        // Port zero is deliberately unusable. min_connections=0 keeps these real
        // native pools disconnected; metrics must read their local state only.
        let postgres = sea_orm::sqlx::postgres::PgPoolOptions::new()
            .min_connections(0)
            .max_connections(7)
            .connect_lazy("postgres://unused@127.0.0.1:0/unused")
            .unwrap();
        let mysql = sea_orm::sqlx::mysql::MySqlPoolOptions::new()
            .min_connections(0)
            .max_connections(9)
            .connect_lazy("mysql://unused@127.0.0.1:0/unused")
            .unwrap();
        for (db, maximum) in [
            (sea_orm::DatabaseConnection::from(postgres), 7),
            (sea_orm::DatabaseConnection::from(mysql), 9),
        ] {
            let recorder = std::sync::Arc::new(PoolCapture::default());
            let handles = handles_with_recorder(db, &recorder);
            handles.record_pool_metrics("main");
            assert_eq!(
                *recorder.0.lock().unwrap(),
                vec![("main.writer".to_owned(), 0, 0, Some(maximum))]
            );
            handles.close().await.unwrap();
        }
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

    /// Validation accepts the scheme in any case and after leading whitespace, so the `SQLite`
    /// connection settings must see those URLs as `SQLite` too.
    #[test]
    fn sqlite_scheme_case_and_leading_whitespace_are_normalized() {
        assert_eq!(
            normalize_database_url("SQLite://data/asterdrive.db"),
            "sqlite://data/asterdrive.db?mode=rwc"
        );
        assert_eq!(
            normalize_database_url(" SQLITE::memory:"),
            "sqlite::memory:"
        );
        assert_eq!(
            normalize_database_url("Sqlite:data.db?mode=ro"),
            "sqlite:data.db?mode=ro"
        );
        assert_eq!(
            normalize_database_url(" postgres://db.example/app"),
            "postgres://db.example/app"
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

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_reader_pool_skips_memory_databases() {
        assert!(super::sqlite::reader_pool_enabled(&normalize_database_url(
            "SQLite://data.db"
        )));
        assert!(!super::sqlite::reader_pool_enabled("sqlite::memory:"));
        assert!(!super::sqlite::reader_pool_enabled(
            "sqlite://memory-test?mode=memory&cache=shared"
        ));
        assert!(super::sqlite::reader_pool_enabled(
            "sqlite:///var/lib/asterdrive/app.db?mode=rwc"
        ));
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_reader_url_forces_read_only_mode() {
        assert_eq!(
            super::sqlite::reader_url("sqlite:///var/lib/asterdrive/app.db?mode=rwc"),
            "sqlite:///var/lib/asterdrive/app.db?mode=ro"
        );
        assert_eq!(
            super::sqlite::reader_url("sqlite:///var/lib/asterdrive/app.db?cache=shared"),
            "sqlite:///var/lib/asterdrive/app.db?mode=ro&cache=shared"
        );
        assert_eq!(
            super::sqlite::reader_url("sqlite:///var/lib/asterdrive/app.db?"),
            "sqlite:///var/lib/asterdrive/app.db?mode=ro"
        );
        assert_eq!(
            super::sqlite::reader_url("sqlite:///var/lib/asterdrive/app.db?&cache=shared"),
            "sqlite:///var/lib/asterdrive/app.db?mode=ro&cache=shared"
        );
        assert_eq!(
            super::sqlite::reader_url("sqlite:///var/lib/asterdrive/app.db?mode=rwc&"),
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

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_connector_accepts_windows_style_urls() {
        let url = format!(
            "sqlite://windows\\sqlite-url-{}?mode=memory&cache=shared",
            uuid::Uuid::new_v4()
        );
        let handles = super::Database::connect(&DatabaseConfig {
            url: url.into(),
            pool_size: 10,
            retry_count: 3,
        })
        .open()
        .await
        .expect("sqlite connection should succeed for Windows-style URL");

        handles
            .writer()
            .execute_unprepared("SELECT 1;")
            .await
            .expect("sqlite query should succeed");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_memory_handles_use_single_connection() {
        let cfg = DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 4,
            retry_count: 0,
        };
        let mut handles = super::Database::connect(&cfg)
            .open()
            .await
            .expect("sqlite memory writer should connect");
        handles
            .attach_reader()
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

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_reader_pool_is_query_only() {
        let database = SqliteTestDatabase::new("reader-pool");
        let cfg = DatabaseConfig {
            url: database.url().into(),
            pool_size: 4,
            retry_count: 0,
        };
        let mut handles = super::Database::connect(&cfg)
            .open()
            .await
            .expect("sqlite writer should connect");
        handles
            .attach_reader()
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

    #[cfg(feature = "sqlite")]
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
        let mut handles = super::Database::connect(&cfg)
            .open()
            .await
            .expect("sqlite writer should connect");
        handles
            .attach_reader()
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
