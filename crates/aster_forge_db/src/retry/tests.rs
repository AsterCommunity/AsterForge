#![expect(
    clippy::future_not_send,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use super::*;
#[cfg(feature = "sqlite")]
use crate::ExecuteSql as _;
use crate::{DatabaseErrorKind, DbError};
use sea_orm::{ConnAcquireErr, DbErr, RuntimeErr};
use std::sync::atomic::{AtomicUsize, Ordering};

fn zero_delay_config(max_retries: u32) -> RetryConfig {
    RetryConfig {
        max_retries,
        base_delay: std::time::Duration::from_millis(0),
        max_delay: std::time::Duration::from_millis(0),
        deadline: None,
    }
}

fn inferred(kind: DatabaseErrorKind) -> DbError {
    DbError::Inferred {
        kind,
        what: "a test conflict",
    }
}

/// Runs `with_connect_retry` over attempts that fail with `error()` until `failures` attempts ran, and
/// returns the result and the number of attempts.
async fn run(
    max_retries: u32,
    failures: usize,
    error: impl Fn() -> DbError,
) -> (Result<&'static str, DbError>, usize) {
    let attempts = AtomicUsize::new(0);
    let result = with_connect_retry("test", &zero_delay_config(max_retries), || {
        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
        let result = if attempt < failures {
            Err(error())
        } else {
            Ok("ok")
        };
        async move { result }
    })
    .await;
    (result, attempts.load(Ordering::SeqCst))
}

#[tokio::test]
async fn transient_locking_conflicts_are_retried_until_success() {
    for kind in [
        DatabaseErrorKind::Deadlock,
        DatabaseErrorKind::SerializationFailure,
        DatabaseErrorKind::LockTimeout,
    ] {
        let (result, attempts) = run(3, 2, || inferred(kind)).await;
        assert_eq!(result.unwrap(), "ok", "{kind:?}");
        assert_eq!(attempts, 3, "{kind:?}");
    }
}

/// `DbErr::Conn` and `DbErr::ConnectionAcquire` obtained no connection: no statement ran.
#[tokio::test]
async fn connection_failures_are_retried() {
    for error in [
        DbErr::Conn(RuntimeErr::Internal("connection refused".to_owned())),
        DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
    ] {
        let (result, attempts) = run(3, 1, || DbError::from(error.clone())).await;
        assert_eq!(result.unwrap(), "ok");
        assert_eq!(attempts, 2);
    }
}

/// A lost connection, an unclassified driver error and a constraint are returned at once.
#[tokio::test]
async fn errors_without_retry_evidence_stop_immediately() {
    for kind in [
        DatabaseErrorKind::ConnectionLost,
        DatabaseErrorKind::UniqueConstraint,
        DatabaseErrorKind::ForeignKeyConstraint,
    ] {
        let (result, attempts) = run(3, 5, || inferred(kind)).await;
        assert_eq!(result.unwrap_err().database_error_kind(), Some(kind));
        assert_eq!(attempts, 1, "{kind:?}");
    }
    let (result, attempts) = run(3, 5, || {
        DbError::from(DbErr::Custom("deadlock detected".to_owned()))
    })
    .await;
    assert!(matches!(result.unwrap_err(), DbError::Driver(_)));
    assert_eq!(attempts, 1, "message text never classifies");
}

/// A connect the driver refused for its configuration (sqlx's `Error::Configuration`) is
/// returned at once: another attempt parses the same URL (#611).
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[tokio::test]
async fn a_refused_configuration_is_not_retried() {
    let (result, attempts) = run(3, 5, || {
        DbError::from(DbErr::Conn(RuntimeErr::SqlxError(std::sync::Arc::new(
            sea_orm::sqlx::Error::Configuration("unknown option".into()),
        ))))
    })
    .await;
    assert!(!result.unwrap_err().is_retryable());
    assert_eq!(attempts, 1);
}

/// A lost connection as the driver reports it: a socket error on a statement.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[tokio::test]
async fn a_connection_lost_during_a_statement_is_not_retried() {
    let lost = || {
        DbError::from(DbErr::Query(RuntimeErr::SqlxError(std::sync::Arc::new(
            sea_orm::sqlx::Error::Io(std::io::ErrorKind::UnexpectedEof.into()),
        ))))
    };
    let (result, attempts) = run(3, 5, lost).await;
    let error = result.unwrap_err();
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::ConnectionLost)
    );
    let DbError::Driver(driver) = &error else {
        panic!("expected a driver error, got {error:?}");
    };
    assert_eq!(driver.stage(), crate::DriverStage::Operation);
    assert_eq!(attempts, 1);
}

#[tokio::test]
async fn the_last_error_is_returned_when_the_budget_is_spent() {
    let connect = || DbError::from(DbErr::ConnectionAcquire(ConnAcquireErr::Timeout));
    let (result, attempts) = run(2, 10, connect).await;
    assert!(result.unwrap_err().is_retryable());
    assert_eq!(attempts, 3);

    let (result, attempts) = run(0, 10, connect).await;
    assert!(matches!(result.unwrap_err(), DbError::Driver(_)));
    assert_eq!(attempts, 1, "a zero budget runs exactly one attempt");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn real_sqlite_busy_is_retryable_and_a_unique_violation_is_not() {
    use aster_forge_test::temp::SqliteTestDatabase;
    use sea_orm::{ConnectOptions, SqlxSqliteConnector};

    let database = SqliteTestDatabase::new("retry-busy");
    let locker = SqlxSqliteConnector::connect(ConnectOptions::new(database.url()))
        .await
        .unwrap();
    let contender = SqlxSqliteConnector::connect(ConnectOptions::new(database.url()))
        .await
        .unwrap();
    contender
        .execute_sql("PRAGMA busy_timeout=0;")
        .await
        .unwrap();
    locker
        .execute_sql("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT UNIQUE);")
        .await
        .unwrap();
    locker
        .execute_sql("INSERT INTO items (name) VALUES ('a');")
        .await
        .unwrap();
    locker.execute_sql("BEGIN IMMEDIATE;").await.unwrap();
    locker
        .execute_sql("INSERT INTO items (id) VALUES (2);")
        .await
        .unwrap();

    let busy = DbError::from(
        contender
            .execute_sql("INSERT INTO items (id) VALUES (3);")
            .await
            .unwrap_err(),
    );
    locker.execute_sql("ROLLBACK;").await.unwrap();
    assert!(busy.is_retryable(), "SQLITE_BUSY is transient: {busy}");
    assert_eq!(
        busy.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout)
    );

    let unique = DbError::from(
        contender
            .execute_sql("INSERT INTO items (name) VALUES ('a');")
            .await
            .unwrap_err(),
    );
    assert!(!unique.is_retryable());
    assert_eq!(
        unique.database_error_kind(),
        Some(DatabaseErrorKind::UniqueConstraint)
    );
    contender.close().await.unwrap();
    locker.close().await.unwrap();
}

#[test]
fn calculate_delay_applies_jitter_and_hard_caps_max_delay() {
    let config = RetryConfig {
        max_retries: 3,
        base_delay: std::time::Duration::from_millis(100),
        max_delay: std::time::Duration::from_millis(250),
        deadline: None,
    };

    let expected_bounds = [(0, 50, 150), (1, 100, 250), (2, 200, 250), (8, 250, 250)];

    for (attempt, min_ms, max_ms) in expected_bounds {
        for _ in 0..64 {
            let delay_ms = duration_to_u64_millis_saturating(calculate_delay(&config, attempt));
            assert!(
                (min_ms..=max_ms).contains(&delay_ms),
                "attempt {attempt} produced {delay_ms}ms outside [{min_ms}, {max_ms}]"
            );
        }
    }
    let samples: Vec<_> = (0..64).map(|_| calculate_delay(&config, 0)).collect();
    assert!(
        samples
            .iter()
            .any(|delay| *delay != std::time::Duration::from_millis(100)),
        "jitter must vary the delay: {samples:?}"
    );
}

#[test]
fn calculate_delay_handles_zero_and_initial_above_max_boundaries() {
    let zero_base = RetryConfig {
        max_retries: 1,
        base_delay: std::time::Duration::from_millis(0),
        max_delay: std::time::Duration::from_millis(100),
        deadline: None,
    };
    let zero_max = RetryConfig {
        max_retries: 1,
        base_delay: std::time::Duration::from_millis(100),
        max_delay: std::time::Duration::from_millis(0),
        deadline: None,
    };
    let initial_above_max = RetryConfig {
        max_retries: 1,
        base_delay: std::time::Duration::from_secs(1),
        max_delay: std::time::Duration::from_millis(250),
        deadline: None,
    };

    for attempt in [0, 1, u32::MAX] {
        assert_eq!(calculate_delay(&zero_base, attempt), Duration::ZERO);
        assert_eq!(calculate_delay(&zero_max, attempt), Duration::ZERO);
        assert_eq!(
            calculate_delay(&initial_above_max, attempt),
            Duration::from_millis(250)
        );
    }
}

/// Each failed attempt logs one decision with its inputs: a WARN retry with its delay, then a
/// DEBUG refusal with its reason; the error itself is returned, not logged again.
#[tokio::test]
async fn retry_decisions_carry_the_attempt_and_the_reason() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    let logs = CapturedLogs::new();
    let (result, attempts) = logs
        .capture_future(run(1, 5, || inferred(DatabaseErrorKind::Deadlock)))
        .await;
    assert!(result.is_err());
    assert_eq!(attempts, 2);
    let events = logs.events();
    let text = logs.text();
    assert_eq!(events.len(), 2, "{text}");
    let retried = &events[0];
    assert_eq!(retried.level, Level::Warn, "{text}");
    assert_eq!(retried.message, "retrying database operation");
    for (field, value) in [
        ("operation", "test"),
        ("attempt", "1"),
        ("max_attempts", "2"),
        ("delay_ms", "0"),
        ("error_kind", "deadlock"),
    ] {
        assert_eq!(retried.field(field), Some(value), "{field}: {text}");
    }
    let refused = &events[1];
    assert_eq!(refused.level, Level::Debug, "{text}");
    assert_eq!(refused.message, "database operation not retried");
    assert_eq!(refused.field("attempt"), Some("2"));
    assert_eq!(refused.field("reason"), Some("budget_spent"));
    assert_eq!(refused.field("error_kind"), Some("deadlock"));
    assert_eq!(
        refused.field("error"),
        None,
        "the returned error is not logged"
    );

    let logs = CapturedLogs::new();
    let (result, attempts) = logs
        .capture_future(run(3, 1, || inferred(DatabaseErrorKind::UniqueConstraint)))
        .await;
    assert!(result.is_err());
    assert_eq!(attempts, 1);
    let events = logs.events();
    assert_eq!(events.len(), 1, "{}", logs.text());
    assert_eq!(events[0].field("reason"), Some("not_retryable"));
    assert_eq!(events[0].field("error_kind"), Some("unique_constraint"));
}

/// Connection setup at startup is the one retry an operator sees by default: a WARN per retry.
#[tokio::test]
async fn connect_retries_warn() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    let logs = CapturedLogs::new();
    let attempts = AtomicUsize::new(0);
    let result = logs
        .capture_future(with_connect_retry("connect", &zero_delay_config(1), || {
            attempts.fetch_add(1, Ordering::SeqCst);
            async {
                Err::<(), _>(DbError::from(DbErr::Conn(RuntimeErr::Internal(
                    "refused".into(),
                ))))
            }
        }))
        .await;
    assert!(result.is_err());
    let events = logs.events();
    let text = logs.text();
    let retried: Vec<_> = events
        .iter()
        .filter(|event| event.message == "retrying database operation")
        .collect();
    assert_eq!(retried.len(), 1, "{text}");
    assert_eq!(retried[0].level, Level::Warn, "{text}");
    assert_eq!(retried[0].field("operation"), Some("connect"));
    assert!(retried[0].field("error").is_some(), "{text}");
    assert!(!text.contains("refused"), "driver text stays out: {text}");
}
