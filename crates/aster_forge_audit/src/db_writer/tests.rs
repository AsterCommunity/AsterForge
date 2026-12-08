use super::*;
use aster_forge_db::{DatabaseErrorKind, DriverStage};
use aster_forge_runtime::WriteFailureCause;
use aster_forge_utils::idempotency_key::IdempotencyKey;

fn key(value: &str) -> IdempotencyKey {
    IdempotencyKey::parse(value).expect("a valid key")
}

/// A clock refusal keeps its typed problem as the `source()`, not in the message.
#[test]
fn clock_refusal_keeps_its_problem_as_the_source() {
    use aster_forge_utils::time::TimestampProblem;
    use std::error::Error as _;

    let error = AuditRecordError::Clock(TimestampProblem::LeapSecond);
    assert_eq!(
        error.to_string(),
        "audit record rejected: the store clock read an unstorable time"
    );
    let source = error.source().expect("a source");
    assert_eq!(
        source.downcast_ref::<TimestampProblem>(),
        Some(&TimestampProblem::LeapSecond)
    );
    assert!(AuditRecordError::Full.source().is_none());
}

/// The wait before an unanswered connection is closed doubles up to an hour.
#[test]
fn the_unanswered_limit_is_capped() {
    let next = super::connection::next_limit;
    assert_eq!(next(Duration::from_mins(5)), Duration::from_mins(10));
    assert_eq!(next(Duration::from_mins(40)), Duration::from_hours(1));
    assert_eq!(next(Duration::from_hours(1)), Duration::from_hours(1));
}

/// The record error stays small (Clippy's default 128-byte `result_large_err` threshold)
/// and carries no record.
#[test]
fn record_error_stays_small() {
    let size = std::mem::size_of::<AuditRecordError>();
    assert!(size <= 128, "AuditRecordError is {size} bytes");
}

/// A direct write that is not confirmed yet names no failure, and has no source.
#[test]
fn a_pending_direct_write_formats_without_a_failure() {
    let error = AuditRecordError::DirectPending;
    assert_eq!(format!("{error:?}"), "DirectPending");
    assert_eq!(
        error.to_string(),
        "audit record direct write not confirmed yet"
    );
    assert!(std::error::Error::source(&error).is_none());
    assert!(matches!(
        AuditRecordError::from_rejection(RecordError::DirectPending),
        AuditRecordError::DirectPending
    ));
}

/// A direct-write failure prints only its class: the database error text, which can echo
/// row values, stays inside the variant.
#[test]
fn direct_failure_formats_only_its_class() {
    let failure = classify_failure(AuditLogStoreError::Database(DbError::from(
        sea_orm::DbErr::Custom(
            "duplicate key value violates unique constraint: (entity_name)=(alice-secret)"
                .to_owned(),
        ),
    )));
    let error = AuditRecordError::DirectFailed(failure);
    assert_eq!(
        format!("{error:?}"),
        "DirectFailed { class: NotCommitted, .. }"
    );
    assert!(!format!("{error}").contains("alice-secret"), "{error}");
    let AuditRecordError::DirectFailed(failure) = error else {
        unreachable!("constructed above");
    };
    let WriteFailureCause::Persistence(cause) = failure.cause else {
        panic!("the original failure stays reachable");
    };
    // The store error's own text hides the driver's, and so does its source (#305): only the
    // never-log accessor returns the driver text.
    assert_eq!(cause.to_string(), "the audit log database operation failed");
    let source = std::error::Error::source(&*cause).expect("the DbError as source");
    assert!(!source.to_string().contains("alice-secret"), "{source}");
    assert!(
        !format!("{source:?}").contains("alice-secret"),
        "{source:?}"
    );
    let AuditLogStoreError::Database(DbError::Driver(driver)) = &*cause else {
        panic!("expected a driver error");
    };
    assert!(driver.driver().to_string().contains("alice-secret"));
}

/// Validation errors name the field and the rule, never the value.
#[test]
fn invalid_record_errors_name_the_field_and_never_echo_values() {
    let record = crate::AuditLogCreate {
        idempotency_key: key("invalid-record"),
        user_id: 1,
        action: format!("secret-{}", "x".repeat(80)),
        entity_type: "user".to_owned(),
        entity_id: None,
        entity_name: None,
        details: None,
        ip_address: None,
        user_agent: None,
    };
    let (field, problem) = record.invalid_field().expect("over the limit");
    assert_eq!(
        (field, problem),
        (
            AuditLogField::Action,
            AuditLogFieldProblem::TooLong { max_characters: 64 }
        )
    );
    let error = AuditRecordError::Invalid { field, problem };
    let shown = format!("{error} {error:?}");
    assert!(!shown.contains("secret-"), "{shown}");
}

/// Neither `Debug` nor `Display` can show record contents: the error has none.
#[test]
fn record_error_mapping_drops_the_record() {
    let request = crate::AuditLogCreate {
        idempotency_key: key("dropped-record"),
        user_id: 1,
        action: "secret_action".to_owned(),
        entity_type: "user".to_owned(),
        entity_id: None,
        entity_name: Some("alice".to_owned()),
        details: Some(r#"{"token":"s3cr3t"}"#.to_owned()),
        ip_address: Some("192.0.2.1".to_owned()),
        user_agent: None,
    };
    let record = AuditRecord::accepted(
        request,
        chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("time"),
    );
    for rejection in [
        aster_forge_runtime::RecordError::NotRunning(record.clone()),
        aster_forge_runtime::RecordError::Full(record.clone()),
    ] {
        let error = AuditRecordError::from_rejection(rejection);
        let shown = format!("{error} {error:?}");
        for secret in ["secret_action", "alice", "s3cr3t", "192.0.2.1"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
}

/// The driver's socket failed while it was at `stage`.
fn lost(stage: DriverStage) -> aster_forge_db::DriverError {
    aster_forge_db::DriverError::new(
        stage,
        sea_orm::DbErr::Query(sea_orm::RuntimeErr::SqlxError(std::sync::Arc::new(
            sea_orm::sqlx::Error::Io(std::io::ErrorKind::UnexpectedEof.into()),
        ))),
    )
}

/// Only a lost `COMMIT` answer may have committed: a batch is one transaction. The reason and the
/// native code are what the writer logs.
#[test]
fn only_a_lost_commit_answer_is_an_unknown_commit() {
    let inferred = DbError::Inferred {
        kind: DatabaseErrorKind::SerializationFailure,
        what: "the key disappeared",
    };
    for (error, class, reason, coded) in [
        (
            DbError::CommitOutcomeUnknown(lost(DriverStage::Commit)),
            WriteFailureClass::UnknownCommit,
            "connection_lost",
            true,
        ),
        (
            DbError::Driver(lost(DriverStage::Operation)),
            WriteFailureClass::NotCommitted,
            "connection_lost",
            true,
        ),
        (
            inferred,
            WriteFailureClass::NotCommitted,
            "inferred_conflict",
            false,
        ),
        (
            DbError::from(sea_orm::DbErr::Custom("commit lost".to_owned())),
            WriteFailureClass::NotCommitted,
            "database_error",
            false,
        ),
    ] {
        let failure = classify_failure(AuditLogStoreError::Database(error));
        assert_eq!((failure.class, failure.reason), (class, Some(reason)));
        assert_eq!(failure.native_code.is_some(), coded, "{reason}");
        assert!(matches!(failure.cause, WriteFailureCause::Persistence(_)));
    }
}
