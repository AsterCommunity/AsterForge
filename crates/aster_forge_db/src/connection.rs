//! Database connection helpers and `SQLite` reader/writer pool setup.

use crate::ExecuteSql as _;
use crate::metrics::{DbMetricsRecorder, DbQueryMetric, SharedDbMetricsRecorder};
use crate::{DbConfigProblem, DbError, DriverError, DriverStage, Result, retry};
use sea_orm::{ConnectOptions, DatabaseBackend, DatabaseConnection};

// The split `SQLite` reader pool, which needs the `SQLite` driver.
// The server check of `DatabaseOpen::open` (#536).
mod server;
#[cfg(feature = "sqlite")]
mod sqlite;
// The write probe of `PostgreSQL` and `MySQL` pools (#467).
#[cfg(any(feature = "postgres", feature = "mysql"))]
mod writable;

pub use server::{ServerVersion, UnsupportedServer};

/// Database connection URL input.
#[derive(Clone, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum DatabaseUrl {
    /// A complete database URL, credentials percent-encoded in it.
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

    /// Returns the complete URL when this input is one.
    #[must_use]
    pub fn as_url(&self) -> Option<&str> {
        match self {
            Self::Url(url) => Some(url),
            Self::Credentials { .. } => None,
        }
    }

    /// Returns the complete URL mutably when this input is one.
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
            .map_err(|error| DbError::Config(DbConfigProblem::BaseUrl(error))),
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
    /// Returns [`DbError::Config`] when the URL is empty or its credentials cannot be combined
    /// with the base URL, or when `pool_size` is zero,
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
    /// The error [`DatabaseConfig::validate`] returns for the same problem.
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
    /// The error of [`DatabaseConfig::validate`].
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
        return Err(DbError::Config(DbConfigProblem::EmptyUrl));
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
        return Err(DbError::Config(DbConfigProblem::ZeroPoolSize));
    }
    Ok(())
}

/// Entry point for opening database handles.
///
/// Opening wraps `SeaORM` connection creation with retry behavior, optional metrics callbacks,
/// and SQLite-specific pooling rules. `SQLite` writer connections are constrained so transaction
/// serialization is explicit, while read-only handles can still be split out when the URL supports
/// it.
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

    /// Validates the configuration, connects the writer with the configured retries, then checks
    /// that Forge supports the server (`MySQL` 8.0.19 or later, not `MariaDB`; #536).
    ///
    /// The reader is the writer until [`DbHandles::attach_reader`] runs, which a product calls
    /// after its migrations: a split `SQLite` reader is read-only and cannot open before the
    /// database file and schema exist.
    ///
    /// # Errors
    ///
    /// Returns the configuration error of [`DatabaseConfig::validate`] (or [`DbError::Tls`] for
    /// a URL that requires TLS in a build without it), the connection error once retries are
    /// exhausted, or, for a `MySQL` server Forge does not support (#536), [`DbError::ServerTooOld`]
    /// (older than 8.0.19), [`DbError::ServerUnsupported`] (`MariaDB`) or
    /// [`DbError::ServerVersionUnreadable`]. These refuse to start; none is retryable.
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
        let writer = retry::with_connect_retry("connect", &retry_config, || {
            Box::pin(connect_once(&config, &url, metrics.clone()))
        })
        .await?;
        // Before anything runs on the server, once per `open`: a dedicated connection reaches
        // the same server and is not checked again.
        if let Err(refusal) = server::check(&writer).await {
            // The refusal is returned; the pool it opened is not kept.
            let _closed = writer.close().await;
            return Err(refusal);
        }
        // Once per process; a dedicated connection may be opened again and again.
        let backend = writer.get_database_backend();
        aster_forge_logging::info!(
            backend = crate::backend_name(backend),
            role = "writer",
            max_connections = max_connections(&config, backend == DatabaseBackend::Sqlite),
            "database connected"
        );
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
    /// Returns [`DbError::ReaderAlreadyAttached`] when the reader is already attached, or the
    /// connection error once retries are exhausted.
    pub async fn attach_reader(&mut self) -> Result<()> {
        if self.reader_attached {
            return Err(DbError::ReaderAlreadyAttached);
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

    /// Opens one more connection to the writer's `PostgreSQL` or `MySQL` database, as a pool of its
    /// own, the way [`DatabaseOpen::open`] connected the writer: the same URL, TLS and session
    /// settings, and the same metrics recorder. One attempt, no retries.
    ///
    /// For work that may get stuck in the middle of a statement: it keeps this connection, not
    /// one of the product's pool. Dropping such work does not end its connection, since the pool
    /// waits for the peer, without a limit when the peer is gone; close this pool first, then
    /// drop the work.
    ///
    /// `None` when there is nothing to keep apart or nothing to connect with: `SQLite` has one
    /// writer connection, which runs a dropped statement to its end, and [`Self::single`] handles
    /// have no configuration. Use [`Self::writer`] then.
    ///
    /// # Errors
    ///
    /// Returns the connection error.
    pub async fn open_dedicated(&self) -> Result<Option<DatabaseConnection>> {
        let Some(config) = &self.config else {
            return Ok(None);
        };
        if self.writer.get_database_backend() == DatabaseBackend::Sqlite {
            return Ok(None);
        }
        let config = DatabaseConfig {
            pool_size: 1,
            ..config.clone()
        };
        let url = config.url.resolve()?;
        connect_once(&config, &url, self.metrics.clone())
            .await
            .map(Some)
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
        reason = "only the SQLite reader pool connects; keep one attach path in every build"
    )
)]
async fn connect_split_reader(handles: &DbHandles) -> Result<Option<DatabaseConnection>> {
    #[cfg(feature = "sqlite")]
    if let Some(config) = &handles.config {
        return sqlite::connect_reader(config, handles.metrics.as_ref()).await;
    }
    let reason = if handles.config.is_some() {
        "not_sqlite"
    } else {
        "single_handle"
    };
    aster_forge_logging::debug!(split = false, reason, "database read/write split decided");
    Ok(None)
}

/// Pings `db`, the primitive behind the standard database health check
/// (`aster_forge_runtime`'s `db` feature registers it as a runtime component).
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn ping_database(db: &DatabaseConnection) -> Result<()> {
    aster_forge_logging::trace!("pinging database health check");
    db.ping().await.map_err(DbError::from)
}

/// Returns the first close failure after both pools have been asked to close.
fn first_close_error(
    reader: Option<std::result::Result<(), sea_orm::DbErr>>,
    writer: std::result::Result<(), sea_orm::DbErr>,
) -> Result<()> {
    let closed = |error| DbError::Driver(DriverError::new(DriverStage::Close, error));
    if let Some(Err(error)) = reader {
        return Err(closed(error));
    }
    writer.map_err(closed)
}

/// A failed connect: the driver error stays inside the [`DriverError`], which never prints it, so
/// the URL and its credentials never reach `Display`, `Debug` or a log line.
fn connect_error(error: sea_orm::DbErr) -> DbError {
    DbError::Driver(DriverError::new(DriverStage::Connect, error))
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
    if cfg!(any(feature = "rustls-aws-lc-rs", feature = "native-tls"))
        || !url_requires_tls(database_url)
    {
        return Ok(());
    }
    Err(DbError::Tls(aster_forge_tls::TlsNotCompiled {
        krate: "aster_forge_db",
        what: "a database URL with `sslmode=require` or `ssl-mode=REQUIRED` (or stricter)",
    }))
}

/// `SQLite` relies on a single pooled connection so concurrent writers are serialized at
/// connection acquisition; repo-layer "lock" helpers do not emulate row locks there.
const fn max_connections(cfg: &DatabaseConfig, is_sqlite: bool) -> u32 {
    if is_sqlite { 1 } else { cfg.pool_size }
}

async fn connect_once(
    cfg: &DatabaseConfig,
    database_url: &str,
    metrics: Option<SharedDbMetricsRecorder>,
) -> Result<DatabaseConnection> {
    let url = normalize_database_url(database_url);
    let is_sqlite = url.starts_with("sqlite:");
    let max_connections = max_connections(cfg, is_sqlite);

    let backend = backend_from_url(&url);
    // The backends `writable::probe_before_acquire` installs the write probe for.
    let write_probe = matches!(
        backend,
        Some(DatabaseBackend::Postgres | DatabaseBackend::MySql)
    );
    aster_forge_logging::debug!(
        backend = backend_of_url(&url),
        role = "writer",
        max_connections,
        min_connections = MIN_CONNECTIONS,
        before_acquire = if write_probe { "write_probe" } else { "ping" },
        "database pool options resolved"
    );
    let mut opt = ConnectOptions::new(&url);
    opt.max_connections(max_connections)
        .min_connections(MIN_CONNECTIONS)
        .sqlx_logging(false)
        .test_before_acquire(true);
    // A `PostgreSQL` or `MySQL` pool checks that the server accepts writes instead of pinging.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    if let Some(backend) = backend {
        writable::probe_before_acquire(&mut opt, backend);
    }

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
    let db = db.map_err(connect_error)?;

    if is_sqlite {
        // PRAGMA failures classify through DbError::from: transient lock contention
        // (SQLITE_BUSY while another process initializes the file) stays retryable,
        // persistent failures (permissions, corrupt file) fail fast.
        db.execute_sql("PRAGMA journal_mode=WAL;")
            .await
            .map_err(DbError::from)?;
        db.execute_sql(SQLITE_BUSY_TIMEOUT_PRAGMA)
            .await
            .map_err(DbError::from)?;
        db.execute_sql("PRAGMA synchronous=NORMAL;")
            .await
            .map_err(DbError::from)?;
        db.execute_sql("PRAGMA foreign_keys=ON;")
            .await
            .map_err(DbError::from)?;
        aster_forge_logging::debug!(
            role = "writer",
            journal_mode = "wal",
            busy_timeout_ms = SQLITE_BUSY_TIMEOUT_MS,
            synchronous = "normal",
            foreign_keys = true,
            "SQLite PRAGMAs applied"
        );
    }

    let mut db = db;
    install_db_metrics(&mut db, metrics);
    Ok(db)
}

/// The fewest connections a Forge pool keeps open.
const MIN_CONNECTIONS: u32 = 1;

/// How long a `SQLite` connection waits for a lock another connection holds, on the writer and
/// every reader connection: [`SQLITE_BUSY_TIMEOUT_PRAGMA`] sets it.
const SQLITE_BUSY_TIMEOUT_MS: u64 = 15_000;

/// Sets [`SQLITE_BUSY_TIMEOUT_MS`] (a unit test keeps the two equal; sqlx takes only a `'static`
/// statement).
const SQLITE_BUSY_TIMEOUT_PRAGMA: &str = "PRAGMA busy_timeout=15000;";

/// The backend a database URL names, from its scheme, before it connects.
fn backend_from_url(url: &str) -> Option<DatabaseBackend> {
    SCHEMES
        .iter()
        .find(|scheme| {
            url.split_once(':')
                .is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case(scheme.name))
        })
        .map(|scheme| scheme.backend)
}

/// The `backend` log field of a database URL, from its scheme, before it connects.
fn backend_of_url(url: &str) -> &'static str {
    backend_from_url(url).map_or("other", crate::backend_name)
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
        metrics.record_db_query(&DbQueryMetric::from_sea_orm(info));
    });
}

#[cfg(test)]
mod tests;
