use super::{DatabaseErrorKind, DbError, connection_lost, database_error_kind_from_signals};

#[test]
fn database_error_kind_covers_common_driver_signals() {
    assert_eq!(
        database_error_kind_from_signals(None, Some(1213), None, None),
        Some(DatabaseErrorKind::Deadlock)
    );
    assert_eq!(
        database_error_kind_from_signals(None, Some(1205), None, None),
        Some(DatabaseErrorKind::LockTimeout)
    );
    assert_eq!(
        database_error_kind_from_signals(None, None, Some("40P01"), None),
        Some(DatabaseErrorKind::Deadlock)
    );
    assert_eq!(
        database_error_kind_from_signals(None, None, Some("40001"), None),
        Some(DatabaseErrorKind::SerializationFailure)
    );
    assert_eq!(
        database_error_kind_from_signals(None, None, Some("55P03"), None),
        Some(DatabaseErrorKind::LockTimeout)
    );
}

#[test]
fn database_error_kind_covers_sqlite_busy_and_locked_families() {
    // SQLITE_BUSY = 5 and SQLITE_LOCKED = 6, including extended variants whose
    // high byte carries extra context (e.g. SQLITE_BUSY_SNAPSHOT = 517).
    for code in [5, 6, 261, 517, 262] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, Some(code)),
            Some(DatabaseErrorKind::LockTimeout),
            "sqlite code {code} should classify as a lock timeout"
        );
    }
    // SQLITE_ERROR = 1 and SQLITE_CONSTRAINT = 19 carry no retryable locking meaning.
    for code in [1, 19, 0] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, Some(code)),
            None,
            "sqlite code {code} should stay unclassified"
        );
    }
}

#[test]
fn database_error_kind_prefers_cross_backend_constraint_kind() {
    assert_eq!(
        database_error_kind_from_signals(
            Some(DatabaseErrorKind::UniqueConstraint),
            Some(1213),
            None,
            None,
        ),
        Some(DatabaseErrorKind::UniqueConstraint)
    );
    assert_eq!(
        database_error_kind_from_signals(
            Some(DatabaseErrorKind::ForeignKeyConstraint),
            None,
            None,
            None
        ),
        Some(DatabaseErrorKind::ForeignKeyConstraint)
    );
    // A SQLite locking code must not override a cross-backend constraint kind.
    assert_eq!(
        database_error_kind_from_signals(
            Some(DatabaseErrorKind::UniqueConstraint),
            None,
            None,
            Some(5)
        ),
        Some(DatabaseErrorKind::UniqueConstraint)
    );
}

#[test]
fn database_error_kind_classifies_sessions_the_server_ended() {
    // PostgreSQL class 57 operator interventions that end the session.
    for code in ["57P01", "57P02", "57P03"] {
        assert_eq!(
            database_error_kind_from_signals(None, None, Some(code), None),
            Some(DatabaseErrorKind::ConnectionLost),
            "{code}"
        );
    }
    // 57014 (query_canceled) and 57P04 (database_dropped) leave the session alone or are not a
    // lost connection to retry.
    for code in ["57014", "57P04", "57000"] {
        assert_eq!(
            database_error_kind_from_signals(None, None, Some(code), None),
            None,
            "{code}"
        );
    }
    // MySQL server shutdown and the inactivity disconnect.
    for number in [1053, 4031] {
        assert_eq!(
            database_error_kind_from_signals(None, Some(number), None, None),
            Some(DatabaseErrorKind::ConnectionLost),
            "{number}"
        );
    }
    // ER_QUERY_INTERRUPTED (KILL QUERY) keeps the connection, and 3169 is never triggered here.
    for number in [1317, 3169, 2013] {
        assert_eq!(
            database_error_kind_from_signals(None, Some(number), None, None),
            None,
            "{number}"
        );
    }
}

#[test]
fn connection_lost_reads_only_the_io_error_kind() {
    use std::io::ErrorKind;

    for kind in [
        ErrorKind::UnexpectedEof,
        ErrorKind::ConnectionReset,
        ErrorKind::ConnectionAborted,
        ErrorKind::BrokenPipe,
        ErrorKind::NotConnected,
    ] {
        assert_eq!(
            connection_lost(kind),
            Some(DatabaseErrorKind::ConnectionLost),
            "{kind:?}"
        );
    }
    // Nothing was connected, or the socket is fine: not a lost connection.
    for kind in [
        ErrorKind::ConnectionRefused,
        ErrorKind::TimedOut,
        ErrorKind::WouldBlock,
        ErrorKind::Interrupted,
        ErrorKind::Other,
    ] {
        assert_eq!(connection_lost(kind), None, "{kind:?}");
    }
}

/// A lost connection reaches `database_error_kind` as a driver I/O error, on a statement or a
/// `COMMIT`; its message never matters.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[test]
fn database_error_kind_classifies_driver_io_errors_by_kind() {
    use sea_orm::{DbErr, RuntimeErr};
    use std::sync::Arc;

    let io = |kind: std::io::ErrorKind, message: &str| {
        Arc::new(sea_orm::sqlx::Error::Io(std::io::Error::new(kind, message)))
    };
    for error in [
        DbErr::Query(RuntimeErr::SqlxError(io(
            std::io::ErrorKind::UnexpectedEof,
            "expected to read 4 bytes, got 0 bytes at EOF",
        ))),
        DbErr::Exec(RuntimeErr::SqlxError(io(
            std::io::ErrorKind::BrokenPipe,
            "",
        ))),
    ] {
        assert_eq!(
            super::database_error_kind(&error),
            Some(DatabaseErrorKind::ConnectionLost),
            "{error:?}"
        );
        let error = DbError::from(error);
        assert_eq!(
            error.database_error_kind(),
            Some(DatabaseErrorKind::ConnectionLost)
        );
        assert!(!error.is_retryable(), "the statement may have run");
    }
    // The same text with a kind that is not a lost connection stays unclassified.
    let refused = DbErr::Query(RuntimeErr::SqlxError(io(
        std::io::ErrorKind::ConnectionRefused,
        "expected to read 4 bytes, got 0 bytes at EOF",
    )));
    assert_eq!(super::database_error_kind(&refused), None);
    // A connection error before any statement keeps its own variant.
    let connect = DbErr::Conn(RuntimeErr::SqlxError(io(
        std::io::ErrorKind::ConnectionReset,
        "reset",
    )));
    assert_eq!(super::database_error_kind(&connect), None);
}

/// `DbErr::Conn` and `DbErr::ConnectionAcquire` are connection failures before any statement at
/// both retry levels: the statement-level classifier and `DbError::is_retryable` agree, and so do
/// they on every other error class.
#[test]
fn both_retry_levels_agree_on_driver_errors() {
    use sea_orm::{ConnAcquireErr, DbErr, RuntimeErr};

    let connect = DbErr::Conn(RuntimeErr::Internal("connection refused".to_owned()));
    assert!(crate::retry::is_retryable_sea_orm_error(&connect));
    let error = DbError::from(connect);
    assert!(matches!(error, DbError::DatabaseConnection(_)), "{error:?}");
    assert!(error.is_retryable());
    assert!(error.to_string().contains("connection refused"));

    for acquire in [ConnAcquireErr::Timeout, ConnAcquireErr::ConnectionClosed] {
        let acquire = DbErr::ConnectionAcquire(acquire);
        assert!(crate::retry::is_retryable_sea_orm_error(&acquire));
        let error = DbError::from(acquire);
        assert!(matches!(error, DbError::DatabaseConnection(_)), "{error:?}");
        assert!(error.is_retryable());
    }

    let custom = DbErr::Custom("deadlock".to_owned());
    assert!(!crate::retry::is_retryable_sea_orm_error(&custom));
    assert!(!DbError::from(custom).is_retryable());
}

#[test]
fn database_error_kind_ignores_unknown_or_non_driver_signals() {
    assert_eq!(
        database_error_kind_from_signals(None, Some(9999), Some("99999"), None,),
        None
    );
    assert_eq!(
        super::database_error_kind(&sea_orm::DbErr::Custom("not a driver error".to_string())),
        None
    );
}

#[test]
fn db_error_constructors_preserve_messages() {
    assert_eq!(
        DbError::database_connection("offline").to_string(),
        "database connection error: offline"
    );
    assert_eq!(
        DbError::database_operation("bad query").to_string(),
        "database operation error: bad query"
    );
    assert_eq!(
        DbError::non_retryable("invalid config").to_string(),
        "non-retryable error: invalid config"
    );
    assert_eq!(DbError::RetryExhausted.to_string(), "retry exhausted");
}

#[test]
fn retryable_classification_matches_error_kind() {
    assert!(DbError::database_connection("offline").is_retryable());
    for kind in [
        DatabaseErrorKind::Deadlock,
        DatabaseErrorKind::SerializationFailure,
        DatabaseErrorKind::LockTimeout,
    ] {
        assert!(
            DbError::database_operation_classified("conflict", kind).is_retryable(),
            "{kind:?} should be retryable"
        );
    }
    // Unclassified operation errors carry no evidence of retry safety.
    assert!(!DbError::database_operation("locked").is_retryable());
    for kind in [
        DatabaseErrorKind::UniqueConstraint,
        DatabaseErrorKind::ForeignKeyConstraint,
    ] {
        assert!(
            !DbError::database_operation_classified("constraint", kind).is_retryable(),
            "{kind:?} should not be retryable"
        );
    }
    assert!(!DbError::RetryExhausted.is_retryable());
    assert!(!DbError::non_retryable("invalid config").is_retryable());
    // A lost connection is classified, but not a transient locking conflict.
    let lost = DbError::database_operation_classified("eof", DatabaseErrorKind::ConnectionLost);
    assert!(!DatabaseErrorKind::ConnectionLost.is_transient_locking());
    assert!(!lost.is_retryable());
    assert_eq!(
        lost.database_error_kind(),
        Some(DatabaseErrorKind::ConnectionLost)
    );
}

#[test]
fn commit_outcome_unknown_preserves_kind_and_marker() {
    let error = DbError::commit_outcome_unknown(
        "connection lost after COMMIT",
        Some(DatabaseErrorKind::Deadlock),
    );
    assert!(error.commit_outcome_is_unknown());
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::Deadlock)
    );
    assert!(!error.is_retryable());
}

#[test]
fn sea_orm_errors_are_mapped_to_operation_errors() {
    let error = DbError::from(sea_orm::DbErr::Custom("custom failure".to_string()));

    assert!(matches!(error, DbError::DatabaseOperation(_)));
    assert!(error.to_string().contains("custom failure"));
}
