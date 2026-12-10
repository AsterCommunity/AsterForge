use super::{DriverError, DriverStage, SqlState};
use crate::DbError;
#[cfg(feature = "sqlite")]
use crate::ExecuteSql as _;
use sea_orm::{ConnAcquireErr, DbErr, RuntimeErr};
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use {super::DriverCode, crate::DatabaseErrorKind};

/// Text no `Display` or `Debug` of a [`DriverError`] may contain.
const SECRET: &str = "hunter2-secret";

fn assert_hides(error: &DbError, secret: &str) {
    let display = error.to_string();
    let debug = format!("{error:?}");
    for text in [&display, &debug] {
        assert!(!text.contains(secret), "{text}");
    }
    assert!(
        std::error::Error::source(error).is_none_or(|source| !source.to_string().contains(secret))
    );
}

#[test]
fn sql_states_are_five_ascii_digits_or_uppercase_letters() {
    for code in ["23505", "40P01", "57P01", "HV000"] {
        assert_eq!(
            SqlState::parse(code).map(|state| state.to_string()),
            Some(code.to_owned())
        );
    }
    for code in ["2350", "235050", "40p01", "2350 ", "", "ä3505"] {
        assert_eq!(SqlState::parse(code), None, "{code:?}");
    }
    assert_eq!(
        format!("{:?}", SqlState::parse("23505").unwrap()),
        "\"23505\""
    );
}

/// `Display` and `Debug` print the stage, the class, the code and the kind, never the driver
/// text; only `driver()` returns it, and `source()` is `None`.
#[test]
fn display_and_debug_show_only_signals() {
    let raw = DbErr::Custom(format!("SELECT * FROM users WHERE password = '{SECRET}'"));
    let error = DriverError::new(DriverStage::Operation, raw);
    assert_eq!(
        error.to_string(),
        "database operation failed (custom error)"
    );
    assert_eq!(
        format!("{error:?}"),
        "DriverError { stage: Operation, class: \"custom error\", code: None, kind: None, .. }"
    );
    assert!(std::error::Error::source(&error).is_none());
    assert!(error.driver().to_string().contains(SECRET));
    assert_hides(&DbError::Driver(error.clone()), SECRET);
    assert_hides(&DbError::CommitOutcomeUnknown(error), SECRET);
}

/// A connection failure is always the connect stage, wherever it happened: no statement ran.
#[test]
fn connection_failures_report_the_connect_stage() {
    for (raw, class) in [
        (
            DbErr::Conn(RuntimeErr::Internal(format!(
                "postgres://app:{SECRET}@db/app"
            ))),
            "internal error",
        ),
        (
            DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
            "pool timed out",
        ),
        (
            DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
            "pool closed",
        ),
    ] {
        for stage in [
            DriverStage::Begin,
            DriverStage::Operation,
            DriverStage::Rollback,
        ] {
            let error = DbError::Driver(DriverError::new(stage, raw.clone()));
            let DbError::Driver(driver) = &error else {
                unreachable!()
            };
            assert_eq!(driver.stage(), DriverStage::Connect);
            assert_eq!(
                error.to_string(),
                format!("database connect failed ({class})")
            );
            assert!(error.is_retryable());
            assert_hides(&error, SECRET);
        }
    }
    let error = DbError::from(DbErr::Custom(SECRET.to_owned()));
    assert!(!error.is_retryable());
}

/// The socket error kind is the code of an I/O failure; its message never shows.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[test]
fn io_failures_show_their_kind() {
    use std::sync::Arc;

    let io = |kind| {
        RuntimeErr::SqlxError(Arc::new(sea_orm::sqlx::Error::Io(std::io::Error::new(
            kind, SECRET,
        ))))
    };
    let refused = DbError::from(DbErr::Conn(io(std::io::ErrorKind::ConnectionRefused)));
    assert_eq!(
        refused.to_string(),
        "database connect failed (io error, io connection refused)"
    );
    assert!(refused.is_retryable());
    assert_hides(&refused, SECRET);

    let lost = DbError::from(DbErr::Query(io(std::io::ErrorKind::UnexpectedEof)));
    assert_eq!(
        lost.to_string(),
        "database operation failed (io error, io unexpected end of file, connection lost)"
    );
    let DbError::Driver(driver) = &lost else {
        unreachable!()
    };
    assert_eq!(
        driver.code(),
        Some(DriverCode::Io(std::io::ErrorKind::UnexpectedEof))
    );
    assert_eq!(driver.kind(), Some(DatabaseErrorKind::ConnectionLost));
    assert!(!lost.is_retryable());
    assert_hides(&lost, SECRET);
}

/// A real `SQLite` constraint failure: the driver text names the table and column, and the
/// extended result code is the only thing shown.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_real_sqlite_unique_violation_shows_only_its_code() {
    use sea_orm::Database;

    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_sql("CREATE TABLE secret_accounts (secret_email TEXT UNIQUE)")
        .await
        .unwrap();
    db.execute_sql("INSERT INTO secret_accounts VALUES ('a@example.com')")
        .await
        .unwrap();
    let error = DbError::from(
        db.execute_sql("INSERT INTO secret_accounts VALUES ('a@example.com')")
            .await
            .unwrap_err(),
    );
    let DbError::Driver(driver) = &error else {
        panic!("expected a driver error, got {error:?}");
    };
    assert!(driver.driver().to_string().contains("secret_accounts"));
    assert_eq!(driver.code(), Some(DriverCode::Sqlite(2067)));
    assert_eq!(
        error.to_string(),
        "database operation failed (database error, sqlite code 2067, unique constraint)"
    );
    assert_hides(&error, "secret_");
    assert_hides(&error, "a@example.com");
}

/// The store errors of this crate print no driver text through `Debug` (#261).
#[test]
fn schema_and_stamp_errors_print_no_driver_text() {
    let database = || DbError::from(DbErr::Custom(SECRET.to_owned()));
    let schema = crate::schema::SchemaCheckError::Catalog(database());
    let stamp = crate::lock::StampError::Database(database());
    for text in [
        format!("{schema:?}"),
        schema.to_string(),
        format!("{stamp:?}"),
        stamp.to_string(),
    ] {
        assert!(!text.contains(SECRET), "{text}");
    }
}
