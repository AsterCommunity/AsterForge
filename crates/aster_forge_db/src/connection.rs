//! Database connection helpers and `SQLite` reader/writer pool setup.

use crate::metrics::{DbMetricsRecorder, DbQueryMetric, SharedDbMetricsRecorder};
use crate::{DbConfigProblem, DbError, DbOpenError, DriverError, DriverStage, Result, retry};
use aster_forge_utils::url::CredentialedUrl;
use sea_orm::{ConnectOptions, DatabaseBackend, DatabaseConnection};

// The split `SQLite` reader pool, which needs the `SQLite` driver.
// The server check of `DatabaseOpen::open`, public as `check_server` (#536, #866).
mod server;
#[cfg(feature = "sqlite")]
mod sqlite;
// The write probe of `PostgreSQL` and `MySQL` pools (#467).
#[cfg(any(feature = "postgres", feature = "mysql"))]
mod writable;

pub use server::{ServerVersion, UnsupportedServer, check_server};

/// The default [`DatabaseConfig::pool_size`] and [`DatabaseConfigInput::pool_size`].
pub(crate) const DEFAULT_POOL_SIZE: u32 = 10;

/// The default [`DatabaseConfig::retry_count`] and [`DatabaseConfigInput::retry_count`].
pub const DEFAULT_RETRY_COUNT: u32 = 3;

/// Database connection configuration: what [`DatabaseConfig::opener`] opens. The URL is always set;
/// a product's `[database]` section is a [`DatabaseConfigInput`] that
/// [`DatabaseConfigInput::resolve`] turns into this.
#[derive(Clone, Debug)]
pub struct DatabaseConfig {
    /// Database URL understood by SeaORM/sqlx: a complete URL, or a base URL plus raw
    /// credentials.
    pub url: CredentialedUrl,
    /// Maximum pool size for non-SQLite connections and `SQLite` reader pools.
    pub pool_size: u32,
    /// Number of retries for connection establishment.
    pub retry_count: u32,
}

impl DatabaseConfig {
    /// Checks the configuration without connecting. [`DatabaseConfig::opener`]'s `open` runs this
    /// first, so a bad configuration fails before any retry loop.
    ///
    /// # Errors
    ///
    /// The [`DbConfigProblem`]: the URL is empty or its credentials cannot be combined with the
    /// base URL, `pool_size` is zero, the URL is not a `sqlite:`, `postgres://`, `postgresql://`
    /// or `mysql://` URL ([`DbConfigProblem::UnsupportedUrlScheme`]), or this build does not
    /// compile the backend it names ([`DbConfigProblem::BackendNotCompiled`]; features `sqlite`,
    /// `postgres`, `mysql`).
    pub fn validate(&self) -> std::result::Result<(), DbConfigProblem> {
        validate_url(&self.url)?;
        validate_pool_size(self.pool_size)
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
    pub url: Option<CredentialedUrl>,
    /// Maximum pool size for non-SQLite connections and `SQLite` reader pools.
    pub pool_size: u32,
    /// Number of retries for connection establishment.
    pub retry_count: u32,
}

impl Default for DatabaseConfigInput {
    /// No URL, the default pool size (10) and [`DEFAULT_RETRY_COUNT`].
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
    /// The [`DbConfigProblem`] [`DatabaseConfig::validate`] returns for the same problem.
    pub fn validate(&self) -> std::result::Result<(), DbConfigProblem> {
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
    /// The [`DbConfigProblem`] of [`DatabaseConfig::validate`].
    pub fn resolve(
        self,
        default_url: impl Into<CredentialedUrl>,
    ) -> std::result::Result<DatabaseConfig, DbConfigProblem> {
        let config = DatabaseConfig {
            url: self.url.unwrap_or_else(|| default_url.into()),
            pool_size: self.pool_size,
            retry_count: self.retry_count,
        };
        config.validate()?;
        Ok(config)
    }
}

/// The configuration key every database URL error names.
const URL_FIELD: &str = "database.url";

/// The URL to connect to: blank refused first ([`DbConfigProblem::EmptyUrl`]), then the
/// credentials combined with the base URL ([`DbConfigProblem::BaseUrl`]). Carries the
/// credentials: never logged.
pub(super) fn resolve_url(url: &CredentialedUrl) -> std::result::Result<String, DbConfigProblem> {
    if url.is_blank() {
        return Err(DbConfigProblem::EmptyUrl);
    }
    url.resolve(URL_FIELD).map_err(DbConfigProblem::BaseUrl)
}

fn validate_url(url: &CredentialedUrl) -> std::result::Result<(), DbConfigProblem> {
    require_supported_scheme(&resolve_url(url)?)
}

/// A URL scheme Forge connects to, the backend it names and the feature that compiles that
/// backend's driver.
struct Scheme {
    name: &'static str,
    backend: DatabaseBackend,
    feature: &'static str,
    compiled: bool,
}

/// The schemes Forge connects to. `SQLite` URLs may omit the `//` (`sqlite::memory:`,
/// `sqlite:data.db`); like the URL parser, the comparison ignores ASCII case. `mysql` is `MySQL`
/// only: `mariadb://` is not a supported scheme (#174).
const SCHEMES: [Scheme; 4] = [
    Scheme {
        name: "sqlite",
        backend: DatabaseBackend::Sqlite,
        feature: "sqlite",
        compiled: cfg!(feature = "sqlite"),
    },
    Scheme {
        name: "postgres",
        backend: DatabaseBackend::Postgres,
        feature: "postgres",
        compiled: cfg!(feature = "postgres"),
    },
    Scheme {
        name: "postgresql",
        backend: DatabaseBackend::Postgres,
        feature: "postgres",
        compiled: cfg!(feature = "postgres"),
    },
    Scheme {
        name: "mysql",
        backend: DatabaseBackend::MySql,
        feature: "mysql",
        compiled: cfg!(feature = "mysql"),
    },
];

/// Rejects, before any connection, a URL whose scheme names no supported backend, such as
/// `mariadb://` (#174, #278), and a URL whose backend this build does not compile (#293), naming
/// the feature: `SeaORM` has no driver for either and would fail on every connection retry.
fn require_supported_scheme(url: &str) -> std::result::Result<(), DbConfigProblem> {
    let url = url.trim_start();
    let scheme = url.split_once(':').and_then(|(scheme, _)| {
        SCHEMES
            .iter()
            .find(|supported| scheme.eq_ignore_ascii_case(supported.name))
    });
    match scheme {
        Some(scheme) if scheme.compiled => Ok(()),
        Some(scheme) => Err(DbConfigProblem::BackendNotCompiled {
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
            Err(DbConfigProblem::UnsupportedUrlScheme { scheme })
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

fn validate_pool_size(pool_size: u32) -> std::result::Result<(), DbConfigProblem> {
    if pool_size == 0 {
        return Err(DbConfigProblem::ZeroPoolSize);
    }
    Ok(())
}

/// Opening database handles ([`DatabaseConfig::opener`]) wraps `SeaORM` connection creation with
/// retry behavior, optional metrics callbacks, and SQLite-specific pooling rules. `SQLite` writer connections are constrained so transaction
/// serialization is explicit, while read-only handles can still be split out when the URL supports
/// it.
///
/// ```no_run
/// # async fn example(
/// #     config: &aster_forge_db::DatabaseConfig,
/// #     recorder: aster_forge_db::SharedDbMetricsRecorder,
/// # ) -> Result<(), aster_forge_db::DbOpenError> {
/// let writer = config.opener().metrics(recorder).open().await?;
/// // ... run migrations on writer.writer() ...
/// let db = writer.attach_reader().await?;
/// db.record_pool_metrics("main");
/// # Ok(())
/// # }
/// ```
impl DatabaseConfig {
    /// The builder that opens a database from this configuration: `.metrics(..)` optionally,
    /// then `.open().await`. Without [`DatabaseOpen::metrics`] the handles record no database
    /// metrics.
    #[must_use = "call .open().await to connect"]
    pub fn opener(&self) -> DatabaseOpen {
        DatabaseOpen {
            config: self.clone(),
            metrics: None,
        }
    }
}

/// Builder returned by [`DatabaseConfig::opener`].
#[derive(Clone)]
#[must_use = "call .open().await to connect"]
pub struct DatabaseOpen {
    config: DatabaseConfig,
    metrics: Option<SharedDbMetricsRecorder>,
}

impl DatabaseOpen {
    /// Records every query, and later pool snapshots, through `recorder`. The handles keep it, so
    /// [`DbWriter::attach_reader`] and [`DbHandles::record_pool_metrics`] use it too.
    pub fn metrics(mut self, recorder: SharedDbMetricsRecorder) -> Self {
        self.metrics = Some(recorder);
        self
    }

    /// Validates the configuration, connects the writer with the configured retries, then checks
    /// that Forge supports the server (`MySQL` 8.0.19 or later, not `MariaDB`; #536).
    ///
    /// It returns only the writer ([`DbWriter`]): a product runs its migrations on it, then
    /// [`DbWriter::attach_reader`] turns it into the [`DbHandles`] the service reads and writes
    /// through. A split `SQLite` reader is read-only and cannot open before the database file and
    /// schema exist, and the types make the reader attach exactly once (#611).
    ///
    /// # Timeouts
    ///
    /// Forge sets only the pool acquire timeout (30 s) and, on `SQLite`, the connection's busy
    /// timeout (15 s). It sets no statement-level or lock-level timeout on `PostgreSQL` or
    /// `MySQL`: the server, role or account defaults apply (`PostgreSQL` `statement_timeout` and
    /// `lock_timeout`, `MySQL` `innodb_lock_wait_timeout`, `lock_wait_timeout` and
    /// `max_execution_time`). Bound write transactions with
    /// [`RetryConfig::within`](crate::retry::RetryConfig::within), or configure those defaults
    /// on the server (on `PostgreSQL` a URL `options=-c statement_timeout=...` parameter reaches
    /// the session).
    ///
    /// # Errors
    ///
    /// [`DbOpenError::Config`] for a configuration [`DatabaseConfig::validate`] refuses or a URL
    /// that requires TLS in a build without it, [`DbOpenError::Connect`] once the connection
    /// retries are exhausted, and [`DbOpenError::Server`] for a `MySQL` server Forge does not
    /// support (#536). These refuse to start; none is retryable.
    pub async fn open(self) -> std::result::Result<DbWriter, DbOpenError> {
        self.config.validate()?;
        let url = resolve_url(&self.config.url)?;
        require_tls_backend(&url)?;
        let retry_config = retry::RetryConfig {
            max_retries: self.config.retry_count,
            ..retry::RetryConfig::connection()
        };
        let metrics = self.metrics;
        let config = self.config;
        let writer = retry::with_connect_retry("connect", &retry_config, || {
            Box::pin(connect_once(&config, &url, metrics.clone(), "writer"))
        })
        .await
        .map_err(DbOpenError::Connect)?;
        // Before anything runs on the server, once per `open`: a dedicated connection reaches
        // the same server and is not checked again.
        if let Err(refusal) = check_server(&writer).await {
            // The refusal is returned; the pool it opened is not kept.
            let _closed = writer.close().await;
            return Err(refusal);
        }
        // Once per process; a dedicated connection may be opened again and again.
        let backend = writer.get_database_backend();
        aster_forge_logging::info!(
            backend = crate::backend_name(backend),
            role = "writer",
            max_connections = max_connections(&config, Some(backend)),
            "database connected"
        );
        Ok(DbWriter {
            writer,
            opened: Opened { config, url },
            metrics,
        })
    }
}

/// The writer an opened database starts as ([`DatabaseOpen::open`]): what a product runs its
/// migrations on before [`Self::attach_reader`] turns it into the service's [`DbHandles`].
pub struct DbWriter {
    writer: DatabaseConnection,
    opened: Opened,
    metrics: Option<SharedDbMetricsRecorder>,
}

/// What a pool was opened from: the configuration and the URL it resolved to, so the reader and
/// a dedicated connection connect the same way without resolving it again.
#[derive(Clone)]
struct Opened {
    config: DatabaseConfig,
    url: String,
}

impl std::fmt::Debug for DbWriter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DbWriter")
            .field("backend", &self.writer.get_database_backend())
            .field("metrics", &self.metrics.is_some())
            .finish_non_exhaustive()
    }
}

impl DbWriter {
    /// The writer connection, for the product's migrations.
    #[must_use]
    pub const fn writer(&self) -> &DatabaseConnection {
        &self.writer
    }

    /// Connects the reader once the writer's migrations have run, and returns the handles the
    /// service uses.
    ///
    /// For a file-backed `SQLite` URL this opens a separate read-only (`query_only`) pool of up
    /// to `pool_size` connections; the writer stays a single connection. Other backends, and
    /// in-memory `SQLite`, keep reading through the writer. The reader records through the same
    /// metrics recorder as the writer.
    ///
    /// # Errors
    ///
    /// [`DbOpenError::Connect`] once the reader's connection retries are exhausted; the writer
    /// is closed then.
    pub async fn attach_reader(self) -> std::result::Result<DbHandles, DbOpenError> {
        let reader = match connect_split_reader(&self.opened, self.metrics.as_ref()).await {
            Ok(reader) => reader,
            Err(error) => {
                // Startup stops here; the writer's pool is not kept.
                let _closed = self.writer.close().await;
                return Err(DbOpenError::Connect(error));
            }
        };
        let sqlite_read_write_split = reader.is_some();
        Ok(DbHandles {
            reader: reader.unwrap_or_else(|| self.writer.clone()),
            writer: self.writer,
            sqlite_read_write_split,
            opened: Some(self.opened),
            metrics: self.metrics,
        })
    }

    /// Closes the writer's pool, when startup stops before [`Self::attach_reader`] (a migration
    /// failed).
    ///
    /// # Errors
    ///
    /// The driver error of the close, at [`DriverStage::Close`].
    pub async fn close(self) -> Result<()> {
        self.writer
            .close()
            .await
            .map_err(|error| DbError::Driver(DriverError::new(DriverStage::Close, error)))
    }
}

/// Writer and reader database handles, with the metrics recorder they were opened with: what a
/// service reads and writes through, from [`DbWriter::attach_reader`] (or `DbHandles::single` in tests).
#[derive(Clone)]
pub struct DbHandles {
    writer: DatabaseConnection,
    reader: DatabaseConnection,
    sqlite_read_write_split: bool,
    opened: Option<Opened>,
    metrics: Option<SharedDbMetricsRecorder>,
}

impl std::fmt::Debug for DbHandles {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DbHandles")
            .field("backend", &self.writer.get_database_backend())
            .field("sqlite_read_write_split", &self.sqlite_read_write_split)
            .field("metrics", &self.metrics.is_some())
            .finish_non_exhaustive()
    }
}

impl DbHandles {
    /// Reads native pool state without SQL, network access or fictitious reader pools, and
    /// reports it to the recorder these handles were opened with. Without a recorder (opened
    /// without [`DatabaseOpen::metrics`], or built by `DbHandles::single`) this does nothing.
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

    /// Wraps an existing connection as both writer and reader, with no metrics recorder and no
    /// configuration (so [`Self::open_dedicated`] has nothing to open). Tests only (feature
    /// `test-support`): it skips every check of [`DatabaseOpen::open`] (configuration, TLS, the
    /// server version, the reader split), so production handles come only from
    /// [`DbWriter::attach_reader`] (#611).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn single(db: DatabaseConnection) -> Self {
        Self {
            writer: db.clone(),
            reader: db,
            sqlite_read_write_split: false,
            opened: None,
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
    /// writer connection, which runs a dropped statement to its end, and `DbHandles::single` handles
    /// have no configuration. Use [`Self::writer`] then.
    ///
    /// # Errors
    ///
    /// Returns the connection error.
    pub async fn open_dedicated(&self) -> Result<Option<DatabaseConnection>> {
        let Some(opened) = &self.opened else {
            return Ok(None);
        };
        if self.writer.get_database_backend() == DatabaseBackend::Sqlite {
            return Ok(None);
        }
        let config = DatabaseConfig {
            pool_size: 1,
            ..opened.config.clone()
        };
        connect_once(&config, &opened.url, self.metrics.clone(), "dedicated")
            .await
            .map(Some)
            .map_err(DbError::Driver)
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

    /// Whether `SQLite` writer and reader use separate pools.
    #[must_use]
    pub fn is_sqlite_read_write_split(&self) -> bool {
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
async fn connect_split_reader(
    opened: &Opened,
    metrics: Option<&SharedDbMetricsRecorder>,
) -> std::result::Result<Option<DatabaseConnection>, DriverError> {
    #[cfg(feature = "sqlite")]
    return sqlite::connect_reader(&opened.config, &opened.url, metrics).await;
    #[cfg(not(feature = "sqlite"))]
    {
        let _ = (opened, metrics);
        aster_forge_logging::debug!(
            split = false,
            reason = "not_sqlite",
            "database read/write split decided"
        );
        Ok(None)
    }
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
fn connect_error(error: sea_orm::DbErr) -> DriverError {
    DriverError::new(DriverStage::Connect, error)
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
fn require_tls_backend(database_url: &str) -> std::result::Result<(), DbConfigProblem> {
    if cfg!(any(feature = "rustls-aws-lc-rs", feature = "native-tls"))
        || !url_requires_tls(database_url)
    {
        return Ok(());
    }
    Err(DbConfigProblem::TlsNotCompiled(
        aster_forge_tls::TlsNotCompiled {
            krate: "aster_forge_db",
            what: "a database URL with `sslmode=require` or `ssl-mode=REQUIRED` (or stricter)",
        },
    ))
}

/// `SQLite` relies on a single pooled connection so concurrent writers are serialized at
/// connection acquisition; repo-layer "lock" helpers do not emulate row locks there.
fn max_connections(cfg: &DatabaseConfig, backend: Option<DatabaseBackend>) -> u32 {
    if backend == Some(DatabaseBackend::Sqlite) {
        1
    } else {
        cfg.pool_size
    }
}

async fn connect_once(
    cfg: &DatabaseConfig,
    database_url: &str,
    metrics: Option<SharedDbMetricsRecorder>,
    role: &'static str,
) -> std::result::Result<DatabaseConnection, DriverError> {
    let url = normalize_database_url(database_url);
    #[cfg(feature = "sqlite")]
    let is_sqlite = url.starts_with("sqlite:");
    let backend = backend_from_url(&url);
    let max_connections = max_connections(cfg, backend);

    // The backends `writable::probe_before_acquire` installs the write probe for.
    let write_probe = matches!(
        backend,
        Some(DatabaseBackend::Postgres | DatabaseBackend::MySql)
    );
    aster_forge_logging::debug!(
        backend = backend_of_url(&url),
        role,
        max_connections,
        min_connections = MIN_CONNECTIONS,
        before_acquire = if write_probe { "write_probe" } else { "ping" },
        "database pool options resolved"
    );
    let mut opt = ConnectOptions::new(&url);
    opt.max_connections(max_connections)
        .min_connections(MIN_CONNECTIONS)
        .sqlx_logging(false)
        .test_before_acquire(true)
        .acquire_timeout(ACQUIRE_TIMEOUT);
    // A `PostgreSQL` or `MySQL` pool checks that the server accepts writes instead of pinging.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    if let Some(backend) = backend {
        writable::probe_before_acquire(&mut opt, backend, role);
    }
    #[cfg(feature = "sqlite")]
    if is_sqlite {
        // Validate the file and run the full setup on one connection before creating the pool:
        // sqlx retries every `after_connect` error until acquire_timeout, which would turn a
        // permanent setup failure (`file is not a database`, read-only) into `PoolTimedOut`
        // and drop the driver reason. The pool's `after_connect` still reapplies the
        // connection-local PRAGMAs to every replacement connection.
        check_sqlite_writer_setup(&url).await?;
        opt.map_sqlx_sqlite_pool_opts(|pool_options| {
            pool_options.after_connect(|conn, _meta| {
                Box::pin(async move {
                    apply_sqlite_connection_pragmas(conn).await?;
                    Ok(())
                })
            })
        });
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

    #[cfg(feature = "sqlite")]
    if is_sqlite {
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

/// A failed session setup statement (a `SQLite` PRAGMA), classified like any statement.
#[cfg(feature = "sqlite")]
fn setup_error(error: sea_orm::DbErr) -> DriverError {
    DriverError::new(DriverStage::Operation, error)
}

/// How long a pool acquisition waits for a free connection, matching `sqlx`'s default explicitly
/// so a change to that default cannot change Forge's timeout unnoticed.
const ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Opens a one-off `SQLite` writer connection and applies the full startup setup: the
/// file-level `journal_mode=WAL` and the connection-local PRAGMAs. A permanent setup error is
/// returned immediately with its driver cause at [`DriverStage::Operation`]; the pool's
/// `after_connect` cannot do this because `sqlx` retries its errors until `acquire_timeout`.
#[cfg(feature = "sqlite")]
async fn check_sqlite_writer_setup(url: &str) -> std::result::Result<(), DriverError> {
    use sea_orm::sqlx::{Connection as _, Executor as _};

    let options = url
        .parse::<sea_orm::sqlx::sqlite::SqliteConnectOptions>()
        .map_err(|error| connect_error(sqlx_conn_error(error)))?
        // SQLx runs its default `PRAGMA foreign_keys=ON` while connecting; leaving it on would
        // classify the first statement error (a non-database file) as a connection failure. The
        // preflight runs the explicit PRAGMAs below so their failures stay `DriverStage::Operation`.
        .foreign_keys(false);
    // A file URL that names no `mode=` keeps sqlx's default `mode=rw`: a missing file fails as
    // `Unreachable`, which hides that `mode=rwc` was what the configuration lacked. Hint at DEBUG
    // when that is the cause (the error itself is returned, so not WARN).
    let missing_mode = sqlite_url_lacks_mode(url) && !options.get_filename().exists();
    let mut connection = sea_orm::sqlx::SqliteConnection::connect_with(&options)
        .await
        .map_err(|error| {
            if missing_mode {
                aster_forge_logging::debug!(
                    backend = "sqlite",
                    reason = "sqlite_url_missing_mode_rwc",
                    "SQLite database file does not exist and the URL has no mode=rwc; add mode=rwc to create it"
                );
            }
            connect_error(sqlx_conn_error(error))
        })?;
    let setup = async {
        connection.execute("PRAGMA journal_mode=WAL;").await?;
        apply_sqlite_connection_pragmas(&mut connection).await
    }
    .await;
    let _closed = connection.close().await;
    setup.map_err(|error| setup_error(sqlx_statement_error(error)))
}

/// Wraps a raw `sqlx` connection error as `SeaORM`'s connection error without losing its structure.
#[cfg(feature = "sqlite")]
fn sqlx_conn_error(error: sea_orm::sqlx::Error) -> sea_orm::DbErr {
    sea_orm::DbErr::Conn(sea_orm::RuntimeErr::SqlxError(std::sync::Arc::new(error)))
}

/// Wraps a raw `sqlx` statement error as `SeaORM`'s execution error: `DriverError::new` keeps the
/// statement stage instead of forcing [`DriverStage::Connect`] for connection errors.
#[cfg(feature = "sqlite")]
fn sqlx_statement_error(error: sea_orm::sqlx::Error) -> sea_orm::DbErr {
    sea_orm::DbErr::Exec(sea_orm::RuntimeErr::SqlxError(std::sync::Arc::new(error)))
}

/// The connection-local PRAGMAs every `SQLite` pool connection runs in `after_connect`.
#[cfg(feature = "sqlite")]
async fn apply_sqlite_connection_pragmas(
    conn: &mut sea_orm::sqlx::SqliteConnection,
) -> std::result::Result<(), sea_orm::sqlx::Error> {
    use sea_orm::sqlx::Executor as _;
    conn.execute(SQLITE_BUSY_TIMEOUT_PRAGMA).await?;
    conn.execute("PRAGMA synchronous=NORMAL;").await?;
    conn.execute("PRAGMA foreign_keys=ON;").await?;
    Ok(())
}

/// The fewest connections a Forge pool keeps open.
const MIN_CONNECTIONS: u32 = 1;

/// How long a `SQLite` connection waits for a lock another connection holds, on the writer and
/// every reader connection: [`SQLITE_BUSY_TIMEOUT_PRAGMA`] sets it.
#[cfg(feature = "sqlite")]
const SQLITE_BUSY_TIMEOUT_MS: u64 = 15_000;

/// Sets [`SQLITE_BUSY_TIMEOUT_MS`] (a unit test keeps the two equal; sqlx takes only a `'static`
/// statement).
#[cfg(feature = "sqlite")]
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
/// ([`require_supported_scheme`]); a `sqlite://` file URL without a query gets `mode=rwc`.
///
/// A URL that already has a query keeps it unchanged, so it must state `mode=rwc` itself to
/// create a missing database file (otherwise sqlx's default `mode=rw` fails to open it). When
/// that happens, [`check_sqlite_writer_setup`] logs the hint `sqlite_url_missing_mode_rwc` at
/// DEBUG.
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

/// Whether a normalized `SQLite` URL names a file without any `mode=` query parameter (no query
/// at all counts). Such a URL uses sqlx's default `mode=rw`, which cannot create a missing file;
/// an in-memory URL is never one of these.
#[cfg(feature = "sqlite")]
fn sqlite_url_lacks_mode(url: &str) -> bool {
    if !url.starts_with(SQLITE_SCHEME) || sqlite::is_memory_url(url) {
        return false;
    }
    !url.split_once('?').is_some_and(|(_, query)| {
        query
            .split('&')
            .filter_map(|param| param.split_once('='))
            .any(|(key, _)| key == "mode")
    })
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
