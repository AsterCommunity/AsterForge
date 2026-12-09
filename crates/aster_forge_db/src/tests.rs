use super::{DatabaseErrorKind, DbError, connection_lost, database_error_kind_from_signals};

#[test]
fn database_error_kind_covers_common_driver_signals() {
    assert_eq!(
        database_error_kind_from_signals(None, Some(1213), None, None, None),
        Some(DatabaseErrorKind::Deadlock)
    );
    assert_eq!(
        database_error_kind_from_signals(None, Some(1205), None, None, None),
        Some(DatabaseErrorKind::LockTimeout)
    );
    assert_eq!(
        database_error_kind_from_signals(None, None, None, Some("40P01"), None),
        Some(DatabaseErrorKind::Deadlock)
    );
    assert_eq!(
        database_error_kind_from_signals(None, None, None, Some("40001"), None),
        Some(DatabaseErrorKind::SerializationFailure)
    );
    assert_eq!(
        database_error_kind_from_signals(None, None, None, Some("55P03"), None),
        Some(DatabaseErrorKind::LockTimeout)
    );
}

#[test]
fn database_error_kind_covers_sqlite_busy_and_locked_families() {
    // SQLITE_BUSY = 5 and SQLITE_LOCKED = 6, including extended variants whose
    // high byte carries extra context (e.g. SQLITE_BUSY_SNAPSHOT = 517).
    for code in [5, 6, 261, 517, 262] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, None, Some(code)),
            Some(DatabaseErrorKind::LockTimeout),
            "sqlite code {code} should classify as a lock timeout"
        );
    }
    // SQLITE_ERROR = 1 carries no retryable locking meaning.
    for code in [1, 0] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, None, Some(code)),
            None,
            "sqlite code {code} should stay unclassified"
        );
    }
}

/// Codes for a server that refuses writes. `PostgreSQL`'s ended sessions stay a lost connection.
#[test]
fn database_error_kind_classifies_read_only_servers() {
    let read_only = Some(DatabaseErrorKind::ReadOnly);
    for number in [1290, 1836] {
        assert_eq!(
            database_error_kind_from_signals(None, Some(number), None, None, None),
            read_only
        );
    }
    assert_eq!(
        database_error_kind_from_signals(None, None, None, Some("25006"), None),
        read_only
    );
    for code in [8, 264, 776, 1032] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, None, Some(code)),
            read_only,
            "sqlite {code}"
        );
    }
    for code in ["57P01", "57P02", "57P03"] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, Some(code), None),
            Some(DatabaseErrorKind::ConnectionLost)
        );
    }
    assert!(!DatabaseErrorKind::ReadOnly.is_transient_locking());
}

/// A missing table, a full disk, a value too long, an internal error, and a trigger's refusal of
/// another class (`P0001`, `MySQL` `45000`) stay unclassified.
#[test]
fn database_error_kind_leaves_other_failures_alone() {
    for code in ["42P01", "53100", "08006", "XX000", "22001", "P0001"] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, Some(code), None),
            None,
            "sqlstate {code}"
        );
    }
    for (number, sqlstate) in [
        (1146, "42S02"),
        (1114, "HY000"),
        (1021, "HY000"),
        (1406, "22001"),
        (1644, "45000"),
        // ER_NON_UNIQ_ERROR: an ambiguous column, filed under SQLSTATE 23000.
        (1052, "23000"),
    ] {
        assert_eq!(
            database_error_kind_from_signals(None, Some(number), Some(sqlstate), None, None),
            None,
            "mysql {number}"
        );
    }
    // SQLITE_FULL, SQLITE_IOERR and SQLITE_ERROR.
    for code in [13, 10, 1] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, None, Some(code)),
            None,
            "sqlite {code}"
        );
    }
}

/// Every other integrity error, by its code: SQLSTATE class 23, the two `MySQL` integrity numbers
/// whose SQLSTATE is `HY000`, and every `SQLITE_CONSTRAINT` code. A unique or foreign-key kind the
/// driver names wins.
#[test]
fn database_error_kind_classifies_integrity_constraints() {
    let integrity = Some(DatabaseErrorKind::IntegrityConstraint);
    for code in ["23000", "23001", "23502", "23514", "23P01"] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, Some(code), None),
            integrity,
            "sqlstate {code}"
        );
    }
    for (number, sqlstate) in [
        (1048, "23000"),
        (1644, "23000"),
        (4025, "23000"),
        (3819, "HY000"),
        (1364, "HY000"),
    ] {
        assert_eq!(
            database_error_kind_from_signals(None, Some(number), Some(sqlstate), None, None),
            integrity,
            "mysql {number}"
        );
    }
    // SQLITE_CONSTRAINT, _CHECK, _NOTNULL, _TRIGGER (a RESTRICT key or a RAISE).
    for code in [19, 275, 1299, 1811] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, None, Some(code)),
            integrity,
            "sqlite {code}"
        );
    }
    assert_eq!(
        database_error_kind_from_signals(
            Some(DatabaseErrorKind::ForeignKeyConstraint),
            Some(1451),
            Some("23000"),
            None,
            None,
        ),
        Some(DatabaseErrorKind::ForeignKeyConstraint)
    );
    for kind in [
        DatabaseErrorKind::UniqueConstraint,
        DatabaseErrorKind::ForeignKeyConstraint,
        DatabaseErrorKind::IntegrityConstraint,
    ] {
        assert!(kind.is_integrity_constraint(), "{kind:?}");
        assert!(!kind.is_transient_locking(), "{kind:?}");
    }
    assert!(!DatabaseErrorKind::LockTimeout.is_integrity_constraint());
}

#[test]
fn database_error_kind_prefers_cross_backend_constraint_kind() {
    assert_eq!(
        database_error_kind_from_signals(
            Some(DatabaseErrorKind::UniqueConstraint),
            Some(1213),
            None,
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
            database_error_kind_from_signals(None, None, None, Some(code), None),
            Some(DatabaseErrorKind::ConnectionLost),
            "{code}"
        );
    }
    // 57014 (query_canceled) leaves the session alone: QueryCancelled, not a lost connection.
    assert_eq!(
        database_error_kind_from_signals(None, None, None, Some("57014"), None),
        Some(DatabaseErrorKind::QueryCancelled)
    );
    // 57P04 (database_dropped) is not a lost connection to retry.
    for code in ["57P04", "57000"] {
        assert_eq!(
            database_error_kind_from_signals(None, None, None, Some(code), None),
            None,
            "{code}"
        );
    }
    // MySQL server shutdown and the inactivity disconnect.
    for number in [1053, 4031] {
        assert_eq!(
            database_error_kind_from_signals(None, Some(number), None, None, None),
            Some(DatabaseErrorKind::ConnectionLost),
            "{number}"
        );
    }
    // ER_QUERY_INTERRUPTED (KILL QUERY) and ER_QUERY_TIMEOUT keep the connection:
    // QueryCancelled.
    for number in [1317, 3024] {
        assert_eq!(
            database_error_kind_from_signals(None, Some(number), None, None, None),
            Some(DatabaseErrorKind::QueryCancelled),
            "{number}"
        );
    }
    assert!(!DatabaseErrorKind::QueryCancelled.is_transient_locking());
    // 3169 is never triggered here.
    for number in [3169, 2013] {
        assert_eq!(
            database_error_kind_from_signals(None, Some(number), None, None, None),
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

/// `DbErr::Conn` and `DbErr::ConnectionAcquire` are connection failures before any statement:
/// the connect stage, retryable. No other error class is retryable without a driver kind.
#[test]
fn connection_failures_are_the_retryable_connect_stage() {
    use crate::DriverStage;
    use sea_orm::{ConnAcquireErr, DbErr, RuntimeErr};

    for raw in [
        DbErr::Conn(RuntimeErr::Internal("connection refused".to_owned())),
        DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
        DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
    ] {
        let error = DbError::from(raw);
        assert!(
            matches!(&error, DbError::Driver(driver) if driver.stage() == DriverStage::Connect),
            "{error:?}"
        );
        assert!(error.is_retryable());
    }

    let custom = DbErr::Custom("deadlock".to_owned());
    assert!(!DbError::from(custom).is_retryable());
}

#[test]
fn database_error_kind_ignores_unknown_or_non_driver_signals() {
    assert_eq!(
        database_error_kind_from_signals(None, Some(9999), None, Some("99999"), None,),
        None
    );
    assert_eq!(
        super::database_error_kind(&sea_orm::DbErr::Custom("not a driver error".to_string())),
        None
    );
}

#[test]
fn db_errors_display_fixed_text() {
    assert_eq!(
        DbError::Inferred {
            kind: DatabaseErrorKind::SerializationFailure,
            what: "the row holding the key disappeared",
        }
        .to_string(),
        "the row holding the key disappeared (classified as serialization failure)"
    );
    assert_eq!(
        DbError::Timeout {
            operation: "connect",
            attempt_timeout: std::time::Duration::from_secs(2),
        }
        .to_string(),
        "database operation connect timed out after 2000 ms"
    );
    assert_eq!(
        DbError::ReaderAlreadyAttached.to_string(),
        "the database reader is already attached"
    );
    assert_eq!(
        DbError::CommitOutcomeUnknown(crate::DriverError::new(
            crate::DriverStage::Commit,
            sea_orm::DbErr::Custom("lost".to_owned()),
        ))
        .to_string(),
        "the database commit outcome is unknown"
    );
}

#[test]
fn retryable_classification_matches_error_kind() {
    let inferred = |kind| DbError::Inferred {
        kind,
        what: "a test conflict",
    };
    for kind in [
        DatabaseErrorKind::Deadlock,
        DatabaseErrorKind::SerializationFailure,
        DatabaseErrorKind::LockTimeout,
    ] {
        assert!(
            inferred(kind).is_retryable(),
            "{kind:?} should be retryable"
        );
    }
    // Unclassified driver errors carry no evidence of retry safety.
    assert!(!DbError::from(sea_orm::DbErr::Custom("locked".to_owned())).is_retryable());
    for kind in [
        DatabaseErrorKind::UniqueConstraint,
        DatabaseErrorKind::ForeignKeyConstraint,
        DatabaseErrorKind::ReadOnly,
    ] {
        assert!(
            !inferred(kind).is_retryable(),
            "{kind:?} should not be retryable"
        );
    }
    assert!(!DbError::ReaderAlreadyAttached.is_retryable());
    assert!(
        !DbError::Timeout {
            operation: "read",
            attempt_timeout: std::time::Duration::from_millis(1),
        }
        .is_retryable()
    );
    // A lost connection is classified, but not a transient locking conflict.
    let lost = inferred(DatabaseErrorKind::ConnectionLost);
    assert!(!DatabaseErrorKind::ConnectionLost.is_transient_locking());
    assert!(!lost.is_retryable());
    assert_eq!(
        lost.database_error_kind(),
        Some(DatabaseErrorKind::ConnectionLost)
    );
}

#[test]
fn commit_outcome_unknown_is_marked_and_not_retryable() {
    let error = DbError::CommitOutcomeUnknown(crate::DriverError::new(
        crate::DriverStage::Commit,
        sea_orm::DbErr::Custom("connection lost after COMMIT".to_owned()),
    ));
    assert!(error.commit_outcome_is_unknown());
    assert_eq!(error.database_error_kind(), None);
    assert!(!error.is_retryable());
}

#[test]
fn sea_orm_errors_are_driver_errors_at_the_operation_stage() {
    let error = DbError::from(sea_orm::DbErr::Custom("custom failure".to_string()));

    assert!(
        matches!(&error, DbError::Driver(driver) if driver.stage() == crate::DriverStage::Operation)
    );
    assert!(!error.to_string().contains("custom failure"));
}
