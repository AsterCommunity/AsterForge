use super::{first_close_error, normalize_database_url};
#[cfg(feature = "sqlite")]
use crate::ExecuteSql as _;
use crate::connection::{DatabaseConfig, DatabaseConfigInput};
#[cfg(feature = "sqlite")]
use aster_forge_test::temp::SqliteTestDatabase;
use aster_forge_utils::url::CredentialedUrl;
use sea_orm::DbErr;
#[cfg(feature = "sqlite")]
use sea_orm::{ConnectionTrait, TransactionTrait};

#[cfg(feature = "sqlite")]
mod sqlite_url;
#[cfg(feature = "sqlite")]
mod writer_pragmas;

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
    if cfg!(any(feature = "rustls-aws-lc-rs", feature = "native-tls")) {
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
    }
    assert!(super::require_tls_backend("postgres://db.example/app").is_ok());
}

/// Every constructor and the input's `serde` default share one pool and retry default
/// (#197: the pool default is 10, as in the products).
// Resolves a `SQLite` default.
#[cfg(feature = "sqlite")]
#[test]
fn defaults_are_shared() {
    let configs = [
        DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: super::DEFAULT_POOL_SIZE,
            retry_count: crate::DEFAULT_RETRY_COUNT,
        },
        DatabaseConfig {
            url: CredentialedUrl::Credentials {
                base_url: "postgres://db.example/app".into(),
                username: None,
                password: None,
            },
            pool_size: super::DEFAULT_POOL_SIZE,
            retry_count: crate::DEFAULT_RETRY_COUNT,
        },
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
        CredentialedUrl::Credentials {
            base_url: "postgres://db.example/app".into(),
            username: Some("u".to_owned()),
            password: Some("p".to_owned())
        }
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
    use crate::DbConfigProblem;

    DatabaseConfigInput::default().validate().unwrap();
    let empty = DatabaseConfigInput {
        url: Some(CredentialedUrl::Url(" ".to_owned())),
        ..DatabaseConfigInput::default()
    };
    let empty_url = |error: DbConfigProblem| {
        assert!(matches!(error, DbConfigProblem::EmptyUrl), "{error:?}");
    };
    empty_url(empty.validate().unwrap_err());
    empty_url(empty.resolve("sqlite::memory:").unwrap_err());
    empty_url(DatabaseConfigInput::default().resolve("").unwrap_err());
    let zero_pool = DatabaseConfigInput {
        pool_size: 0,
        ..DatabaseConfigInput::default()
    };
    for error in [
        zero_pool.validate().unwrap_err(),
        zero_pool.resolve("sqlite::memory:").unwrap_err(),
    ] {
        assert!(matches!(error, DbConfigProblem::ZeroPoolSize), "{error:?}");
        assert_eq!(
            error.to_string(),
            "invalid database configuration: pool_size must be at least 1"
        );
    }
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
        DatabaseConfig {
            url: url.into(),
            pool_size: super::DEFAULT_POOL_SIZE,
            retry_count: crate::DEFAULT_RETRY_COUNT,
        }
        .validate()
        .unwrap_or_else(|error| {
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
            url: Some(CredentialedUrl::from(url)),
            ..DatabaseConfigInput::default()
        };
        if compiled {
            input
                .validate()
                .unwrap_or_else(|error| panic!("{url}: {error}"));
            continue;
        }
        let expected = |error: &crate::DbConfigProblem| {
            matches!(
                error,
                crate::DbConfigProblem::BackendNotCompiled { backend: got, feature: named }
                    if *got == backend && *named == feature
            )
        };
        let error = input.validate().unwrap_err();
        assert!(expected(&error), "{url}: {error:?}");
        let error = input.resolve("unused").unwrap_err();
        assert!(expected(&error), "{url}: {error:?}");
        let config = DatabaseConfig {
            url: url.into(),
            pool_size: super::DEFAULT_POOL_SIZE,
            retry_count: 10,
        };
        let started = std::time::Instant::now();
        let error = config.opener().open().await.unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(
            matches!(&error, crate::DbOpenError::Config(problem) if expected(problem)),
            "{url}: {error:?}"
        );
        assert_eq!(error.kind(), crate::DbOpenErrorKind::Misconfigured);
        let message = error.to_string();
        assert!(
            message.contains(&format!(
                "enable the `{feature}` feature of aster_forge_db_migration"
            )),
            "{message}"
        );
    }
    assert_eq!(
        crate::DbConfigProblem::BackendNotCompiled {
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
        CredentialedUrl::from("mariadb://user:secret@db.example/app"),
        CredentialedUrl::from("MariaDB://db.example/app"),
        CredentialedUrl::Credentials {
            base_url: "mariadb://db.example/app".into(),
            username: Some("user".to_owned()),
            password: Some("secret".to_owned()),
        },
        CredentialedUrl::from("mssql://db.example/app"),
        CredentialedUrl::from("data.db"),
        CredentialedUrl::from("user:secret@db.example/app"),
        CredentialedUrl::from("user:secret@db.example/app?next=https://example.com"),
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
        let expected = |error: &crate::DbConfigProblem| {
            matches!(
                error,
                crate::DbConfigProblem::UnsupportedUrlScheme { scheme: got }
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
        let error = config.opener().open().await.unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(
            matches!(&error, crate::DbOpenError::Config(problem) if expected(problem)),
            "{url:?}: {error:?}"
        );
        assert_eq!(error.kind(), crate::DbOpenErrorKind::Misconfigured);
        let message = error.to_string();
        assert!(!message.contains("secret"), "{message}");
        assert!(!message.contains("user"), "{message}");
        assert!(message.contains("`mysql://`"), "{message}");
    }
    assert_eq!(
        crate::DbConfigProblem::UnsupportedUrlScheme {
            scheme: Some("mariadb".to_owned())
        }
        .to_string(),
        "unsupported database URL scheme `mariadb`: use a `sqlite:`, `postgres://`, \
             `postgresql://` or `mysql://` URL"
    );
    assert_eq!(
        crate::DbConfigProblem::UnsupportedUrlScheme { scheme: None }.to_string(),
        "unsupported database URL scheme (none): use a `sqlite:`, `postgres://`, \
             `postgresql://` or `mysql://` URL"
    );
}

#[test]
fn credentialed_database_url_is_resolved_and_debug_is_redacted() {
    let raw_password = "db#[]{}^+=*@:/?%\u{5bc6}\u{7801}";
    let input = CredentialedUrl::Credentials {
        base_url: "postgres://db.example:5432/app?sslmode=require".into(),
        username: Some("app-user".to_string()),
        password: Some(raw_password.to_string()),
    };

    let resolved = crate::connection::resolve_url(&input).unwrap();
    assert!(resolved.starts_with("postgres://app-user:"));
    assert!(resolved.ends_with("@db.example:5432/app?sslmode=require"));
    assert!(!resolved.contains(raw_password));

    let debug = format!("{input:?}");
    assert_eq!(debug, "CredentialedUrl::Credentials(<redacted>)");
    assert!(!debug.contains(raw_password));
}

#[test]
fn credentialed_database_url_deserializes_without_serializing_secrets() {
    let raw_username = "app-user@example.com";
    let raw_password = "db#[]{}^+=*@:/?%secret";
    let input: CredentialedUrl = serde_json::from_str(&format!(
            r#"{{"base_url":"postgres://db.example:5432/app","username":"{raw_username}","password":"{raw_password}"}}"#,
        ))
        .unwrap();

    assert_eq!(
        input,
        CredentialedUrl::Credentials {
            base_url: "postgres://db.example:5432/app".into(),
            username: Some(raw_username.to_string()),
            password: Some(raw_password.to_string())
        }
    );

    let serialized = serde_json::to_string(&input).unwrap();
    assert!(serialized.contains("postgres://db.example:5432/app"));
    assert!(!serialized.contains(raw_username));
    assert!(!serialized.contains(raw_password));
    assert!(!serialized.contains("db%23%5B%5D"));
}

#[tokio::test]
async fn invalid_credentialed_database_url_is_a_typed_configuration_error() {
    let raw_password = "raw#database-secret";
    let mut config = DatabaseConfig {
        url: CredentialedUrl::Credentials {
            base_url: "postgres://existing@db.example/app".into(),
            username: Some("replacement".to_string()),
            password: Some(raw_password.to_string()),
        },
        pool_size: super::DEFAULT_POOL_SIZE,
        retry_count: crate::DEFAULT_RETRY_COUNT,
    };
    config.retry_count = 10;

    let error = config.opener().open().await.unwrap_err();
    assert!(
        matches!(
            error,
            crate::DbOpenError::Config(crate::DbConfigProblem::BaseUrl(_))
        ),
        "{error:?}"
    );
    assert_eq!(error.kind(), crate::DbOpenErrorKind::Misconfigured);
    let source = std::error::Error::source(&error).map(ToString::to_string);
    assert!(
        source
            .as_deref()
            .is_some_and(|source| source.contains("must not include userinfo")),
        "{source:?}"
    );
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(raw_password), "{text}");
        assert!(!text.contains("existing"), "{text}");
    }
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

/// The raw text of a close failure, which only the never-log accessor returns.
fn closed_driver_text(error: &crate::DbError) -> String {
    let crate::DbError::Driver(driver) = error else {
        panic!("expected a driver error, got {error:?}");
    };
    assert_eq!(driver.stage(), crate::DriverStage::Close);
    assert_eq!(error.to_string(), "database close failed (custom error)");
    driver.driver().to_string()
}

#[test]
fn first_close_error_prefers_the_reader_failure() {
    let error = first_close_error(
        Some(Err(DbErr::Custom("reader blew up".to_string()))),
        Err(DbErr::Custom("writer blew up".to_string())),
    )
    .expect_err("both pools failing must surface an error");
    assert!(closed_driver_text(&error).contains("reader blew up"));

    let error = first_close_error(
        Some(Err(DbErr::Custom("reader blew up".to_string()))),
        Ok(()),
    )
    .expect_err("reader failure must surface even when the writer closes cleanly");
    assert!(closed_driver_text(&error).contains("reader blew up"));
}

#[test]
fn first_close_error_surfaces_writer_failure_and_clean_runs() {
    let error = first_close_error(
        Some(Ok(())),
        Err(DbErr::Custom("writer blew up".to_string())),
    )
    .expect_err("writer failure must surface when the reader closed cleanly");
    assert!(closed_driver_text(&error).contains("writer blew up"));

    // Single-handle configurations close only the writer.
    let error = first_close_error(None, Err(DbErr::Custom("writer blew up".to_string())))
        .expect_err("writer failure must surface without a split reader");
    assert!(closed_driver_text(&error).contains("writer blew up"));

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
    use super::sqlite::ReaderPool;

    assert_eq!(
        ReaderPool::of(&normalize_database_url("SQLite://data.db")),
        ReaderPool::Split
    );
    assert_eq!(ReaderPool::of("sqlite::memory:"), ReaderPool::InMemory);
    assert_eq!(
        ReaderPool::of("sqlite://memory-test?mode=memory&cache=shared"),
        ReaderPool::InMemory
    );
    assert_eq!(
        ReaderPool::of("sqlite:///var/lib/asterdrive/app.db?mode=rwc"),
        ReaderPool::Split
    );
    assert_eq!(
        ReaderPool::of("postgres://localhost/app"),
        ReaderPool::NotSqlite
    );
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

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_connector_accepts_windows_style_urls() {
    let url = format!(
        "sqlite://windows\\sqlite-url-{}?mode=memory&cache=shared",
        uuid::Uuid::new_v4()
    );
    let handles = (DatabaseConfig {
        url: url.into(),
        pool_size: 10,
        retry_count: 3,
    })
    .opener()
    .open()
    .await
    .expect("sqlite connection should succeed for Windows-style URL")
    .attach_reader()
    .await
    .expect("attach the reader");

    handles
        .writer()
        .execute_sql("SELECT 1;")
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
    let handles = cfg
        .opener()
        .open()
        .await
        .expect("sqlite memory writer should connect")
        .attach_reader()
        .await
        .expect("sqlite memory handles should connect");

    assert!(!handles.is_sqlite_read_write_split());
    assert_eq!(
        handles.writer().get_database_backend(),
        handles.reader().get_database_backend()
    );

    handles
        .close()
        .await
        .expect("single sqlite handles should close");
}

/// A writer that cannot connect once its retries are spent is `DbOpenError::Connect`, which
/// `kind()` reports as `Unreachable` (#611).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_writer_that_cannot_connect_is_unreachable() {
    let directory = aster_forge_test::temp::TestTempDir::new("open-unreachable");
    let url = aster_forge_test::temp::sqlite_database_url(directory.join("missing/app.db"));
    let error = DatabaseConfig {
        url: url.into(),
        pool_size: 1,
        retry_count: 0,
    }
    .opener()
    .open()
    .await
    .expect_err("the directory does not exist");
    assert!(matches!(error, crate::DbOpenError::Connect(_)), "{error:?}");
    assert_eq!(error.kind(), crate::DbOpenErrorKind::Unreachable);
}

/// A URL option the driver refuses (sqlx's typed `Error::Configuration`) is a configuration
/// error, not a network one: `DbOpenError::Connect` with `kind()` `Misconfigured`, with no
/// connect retry (#611). The retry refusal is read from the captured log, not a wall-clock
/// bound: a loaded runner can delay even a refused connection past a guessed threshold.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
#[tokio::test]
async fn a_url_option_the_driver_refuses_is_misconfigured() {
    use aster_forge_logging::test_support::CapturedLogs;

    let directory = aster_forge_test::temp::TestTempDir::new("open-misconfigured");
    let mut urls = Vec::new();
    if cfg!(feature = "sqlite") {
        let sqlite = aster_forge_test::temp::sqlite_database_url(directory.join("app.db"));
        let separator = if sqlite.contains('?') { '&' } else { '?' };
        urls.push(format!("{sqlite}{separator}no_such_option=1"));
    }
    if cfg!(feature = "postgres") {
        urls.push("postgres://forge@127.0.0.1:1/forge?sslmode=bogus".to_owned());
    }
    for url in urls {
        let logs = CapturedLogs::new();
        let config = DatabaseConfig {
            url: url.as_str().into(),
            pool_size: 1,
            retry_count: 5,
        };
        let error = logs
            .capture_future(config.opener().open())
            .await
            .expect_err("the driver refuses the option");
        assert!(matches!(error, crate::DbOpenError::Connect(_)), "{error:?}");
        assert_eq!(error.kind(), crate::DbOpenErrorKind::Misconfigured, "{url}");
        let events = logs.events();
        let text = logs.text();
        assert!(
            events
                .iter()
                .all(|event| event.message != "retrying database operation"),
            "{url}: {text}"
        );
        assert!(
            events.iter().any(|event| {
                event.message == "database operation not retried"
                    && event.field("reason") == Some("not_retryable")
            }),
            "{url}: {text}"
        );
    }
}

/// A reader that cannot connect fails `attach_reader` with `DbOpenError::Connect` and closes the
/// writer, so startup keeps no pool (#611).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_reader_that_cannot_connect_closes_the_writer() {
    let database = SqliteTestDatabase::new("attach-unreachable");
    let writer = DatabaseConfig {
        url: database.url().into(),
        pool_size: 2,
        retry_count: 0,
    }
    .opener()
    .open()
    .await
    .expect("the writer connects");
    let pool = writer.writer().clone();
    pool.execute_sql("SELECT 1")
        .await
        .expect("the writer works");
    // The read-only reader cannot open a file that is gone; the open writer connection keeps it.
    std::fs::remove_file(database.path()).expect("remove the database file");
    let error = writer
        .attach_reader()
        .await
        .expect_err("the reader cannot open a missing file read-only");
    assert!(matches!(error, crate::DbOpenError::Connect(_)), "{error:?}");
    assert_eq!(error.kind(), crate::DbOpenErrorKind::Unreachable);
    let closed = pool
        .execute_sql("SELECT 1")
        .await
        .expect_err("the writer's pool is closed");
    assert_eq!(
        crate::DbError::from(closed).kind(),
        crate::DbErrorKind::Unavailable
    );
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
    let handles = cfg
        .opener()
        .open()
        .await
        .expect("sqlite writer should connect")
        .attach_reader()
        .await
        .expect("sqlite handles should connect");
    assert!(handles.is_sqlite_read_write_split());

    handles
        .writer()
        .execute_sql("CREATE TABLE reader_guard (id INTEGER PRIMARY KEY);")
        .await
        .expect("writer should create table");

    let write_result = handles
        .reader()
        .execute_sql("INSERT INTO reader_guard (id) VALUES (1);")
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
    let handles = cfg
        .opener()
        .open()
        .await
        .expect("sqlite writer should connect")
        .attach_reader()
        .await
        .expect("sqlite handles should connect");
    assert!(handles.is_sqlite_read_write_split());

    handles
        .writer()
        .execute_sql("CREATE TABLE split_guard (id INTEGER PRIMARY KEY, name TEXT);")
        .await
        .expect("writer should create table");
    handles
        .writer()
        .execute_sql("INSERT INTO split_guard (id, name) VALUES (1, 'ready');")
        .await
        .expect("writer should seed row");

    let txn = handles
        .writer()
        .begin()
        .await
        .expect("writer transaction should begin");
    txn.execute_sql("UPDATE split_guard SET name = 'held' WHERE id = 1;")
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

#[cfg(feature = "sqlite")]
#[test]
fn the_busy_timeout_pragma_sets_the_logged_timeout() {
    assert_eq!(
        super::SQLITE_BUSY_TIMEOUT_PRAGMA,
        format!("PRAGMA busy_timeout={};", super::SQLITE_BUSY_TIMEOUT_MS)
    );
}

/// `SQLite` keeps its one writer connection, and handles without a configuration have nothing to
/// connect with. (`aster_forge_audit`'s `own_connection` tests open one on the other backends.)
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_and_single_handles_have_no_dedicated_connection() {
    let handles = (crate::DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .open()
    .await
    .unwrap()
    .attach_reader()
    .await
    .expect("attach the reader");
    assert!(handles.open_dedicated().await.unwrap().is_none());
    let single = crate::DbHandles::single(handles.writer().clone());
    assert!(single.open_dedicated().await.unwrap().is_none());
}

/// Opening the writer and attaching the reader are `Send` futures in every build, whatever
/// backends it compiles, so a product can open its database inside a task a multi-threaded
/// runtime spawns (#688). Compile-time: the bound on `F` fails for a future that holds a `!Send`
/// value across an await.
#[test]
fn open_and_attach_are_send_futures_in_every_build() {
    fn send_future<A, F: Future + Send>(_: impl FnOnce(A) -> F) {}
    send_future(super::DatabaseOpen::open);
    send_future(super::DbWriter::attach_reader);
}

/// Opening the writer and attaching the reader run inside `tokio::spawn` (#688).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_database_opens_inside_a_spawned_task() {
    let opener = DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    }
    .opener();
    let handles = tokio::spawn(async move {
        let writer = opener.open().await.expect("open");
        writer.attach_reader().await.expect("attach the reader")
    })
    .await
    .expect("the task");
    handles.close().await.expect("close");
}
