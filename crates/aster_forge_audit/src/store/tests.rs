//! Store logic that needs no database: entries, request validation and batch folding. The
//! store's queries run against real databases in `tests/audit_table.rs`.

use chrono::{TimeZone, Utc};

use aster_forge_utils::idempotency_key::IdempotencyKey;

use super::entity::{KeyColumn, Model};
use super::{
    AuditLogCreate, AuditLogEntry, AuditLogField, AuditLogFieldProblem, AuditLogStoreError,
    AuditRecord, StoredBatch, retention_cutoff,
};

fn key(value: &str) -> IdempotencyKey {
    IdempotencyKey::parse(value).expect("a valid key")
}

fn model(id: i64) -> Model {
    Model {
        id,
        idempotency_key: KeyColumn(key(&format!("entry:{id}"))),
        request_digest: vec![0; 32],
        user_id: 1,
        action: "a".to_owned(),
        entity_type: "t".to_owned(),
        entity_id: None,
        entity_name: None,
        details: None,
        ip_address: None,
        user_agent: None,
        created_at: Utc.timestamp_opt(1_780_000_000, 0).single().expect("time"),
    }
}

#[test]
fn entries_carry_every_column_of_the_row() {
    let mut row = model(9);
    row.entity_id = Some(i64::MIN);
    row.entity_name = Some("name".to_owned());
    row.details = Some("{}".to_owned());
    row.ip_address = Some("192.0.2.1".to_owned());
    row.user_agent = Some("agent".to_owned());
    let entry = AuditLogEntry::from(row.clone());
    assert_eq!(
        entry,
        AuditLogEntry {
            id: 9,
            idempotency_key: key("entry:9"),
            user_id: row.user_id,
            action: row.action,
            entity_type: row.entity_type,
            entity_id: Some(i64::MIN),
            entity_name: Some("name".to_owned()),
            details: Some("{}".to_owned()),
            ip_address: Some("192.0.2.1".to_owned()),
            user_agent: Some("agent".to_owned()),
            created_at: row.created_at,
        }
    );
}

fn request() -> AuditLogCreate {
    AuditLogCreate {
        idempotency_key: key("limits"),
        user_id: 0,
        action: "a".repeat(64),
        entity_type: "t".repeat(64),
        entity_id: None,
        entity_name: Some("n".repeat(255)),
        details: Some("d".repeat(65_535)),
        ip_address: Some("i".repeat(128)),
        user_agent: Some("u".repeat(512)),
    }
}

/// `seconds` after `1_800_000_000`, the time a writer accepted a record.
fn accepted(seconds: i64) -> chrono::DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + seconds, 0)
        .single()
        .expect("time")
}

/// `request`, accepted `seconds` after `1_800_000_000`.
fn record(request: AuditLogCreate, seconds: i64) -> AuditRecord {
    AuditRecord::accepted(request, accepted(seconds))
}

/// A named change to a valid request, and the exact refusal it must produce.
type Case = (fn(&mut AuditLogCreate), AuditLogField, AuditLogFieldProblem);

fn too_long(max_bytes: usize) -> AuditLogFieldProblem {
    AuditLogFieldProblem::TooLong { max_bytes }
}

/// Every field at its limit is accepted; every field one byte over its limit, empty or blank,
/// or negative is refused with exactly that field and problem, as `InvalidEntry` before any
/// database access.
#[test]
fn validation_refuses_every_field_and_problem_exactly() {
    assert!(request().validate().is_ok(), "every field at its limit");
    let mut system = request();
    system.user_id = 0;
    assert!(system.validate().is_ok(), "user 0 is the system actor");
    let cases: [Case; 11] = [
        (
            |r| r.user_id = -1,
            AuditLogField::UserId,
            AuditLogFieldProblem::Negative,
        ),
        (
            |r| r.user_id = i64::MIN,
            AuditLogField::UserId,
            AuditLogFieldProblem::Negative,
        ),
        (
            |r| r.action.clear(),
            AuditLogField::Action,
            AuditLogFieldProblem::Empty,
        ),
        (
            |r| r.action = " \t".to_owned(),
            AuditLogField::Action,
            AuditLogFieldProblem::Empty,
        ),
        (|r| r.action.push('x'), AuditLogField::Action, too_long(64)),
        (
            |r| r.entity_type = " ".to_owned(),
            AuditLogField::EntityType,
            AuditLogFieldProblem::Empty,
        ),
        (
            |r| r.entity_type.push('x'),
            AuditLogField::EntityType,
            too_long(64),
        ),
        (
            |r| r.entity_name.as_mut().expect("set").push('x'),
            AuditLogField::EntityName,
            too_long(255),
        ),
        (
            |r| r.details.as_mut().expect("set").push('x'),
            AuditLogField::Details,
            too_long(65_535),
        ),
        (
            |r| r.ip_address.as_mut().expect("set").push('x'),
            AuditLogField::IpAddress,
            too_long(128),
        ),
        (
            |r| r.user_agent.as_mut().expect("set").push('x'),
            AuditLogField::UserAgent,
            too_long(512),
        ),
    ];
    for (change, field, problem) in cases {
        let mut record = request();
        change(&mut record);
        let error = record.validate().expect_err("refused");
        assert!(
            matches!(
                error,
                AuditLogStoreError::InvalidEntry { field: f, problem: p } if f == field && p == problem
            ),
            "{field:?} {problem:?}: {error:?}"
        );
        assert_eq!(record.invalid_field(), Some((field, problem)));
        assert_eq!(error.to_string(), format!("{field} {problem}"));
    }
    let mut empty_type = request();
    empty_type.entity_type.clear();
    assert_eq!(
        empty_type.invalid_field(),
        Some((AuditLogField::EntityType, AuditLogFieldProblem::Empty))
    );
}

/// A string field and how to set it.
type StringField = (AuditLogField, fn(&mut AuditLogCreate, String));

/// Puts a NUL at `position` (0 start, 1 middle, 2 end) of `value`.
fn with_nul(value: &str, position: usize) -> String {
    match position {
        0 => format!("\0{value}"),
        1 => format!("{}\0{}", &value[..1], &value[1..]),
        _ => format!("{value}\0"),
    }
}

/// A NUL anywhere in any stored string is `ContainsNul` for that field, whatever its length.
#[test]
fn a_nul_in_any_string_field_is_refused() {
    let fields: [StringField; 6] = [
        (AuditLogField::Action, |r, v| r.action = v),
        (AuditLogField::EntityType, |r, v| r.entity_type = v),
        (AuditLogField::EntityName, |r, v| r.entity_name = Some(v)),
        (AuditLogField::Details, |r, v| r.details = Some(v)),
        (AuditLogField::IpAddress, |r, v| r.ip_address = Some(v)),
        (AuditLogField::UserAgent, |r, v| r.user_agent = Some(v)),
    ];
    for (field, set) in fields {
        for position in 0..3 {
            let mut record = request();
            set(&mut record, with_nul("ab", position));
            assert_eq!(
                record.invalid_field(),
                Some((field, AuditLogFieldProblem::ContainsNul)),
                "{field:?} at {position}"
            );
        }
    }
    assert_eq!(
        format!(
            "{} {}",
            AuditLogField::Details,
            AuditLogFieldProblem::ContainsNul
        ),
        "audit log details must not contain NUL characters"
    );
}

/// The texts name the field and the rule; the database variant hides the driver text.
#[test]
fn error_texts_are_fixed() {
    assert_eq!(
        AuditLogStoreError::InvalidEntry {
            field: AuditLogField::UserAgent,
            problem: too_long(512)
        }
        .to_string(),
        "audit log user agent must be at most 512 bytes"
    );
    assert_eq!(
        format!(
            "{} {}",
            AuditLogField::UserId,
            AuditLogFieldProblem::Negative
        ),
        "audit log user id must be non-negative"
    );
    assert_eq!(
        format!("{} {}", AuditLogField::Action, AuditLogFieldProblem::Empty),
        "audit log action must not be empty"
    );
    let database = AuditLogStoreError::Database(aster_forge_db::DbError::from(
        sea_orm::DbErr::Custom("duplicate key (entity_name)=(alice)".to_owned()),
    ));
    assert_eq!(
        database.to_string(),
        "the audit log database operation failed"
    );
    // The driver text stays inside the `DriverError`: not in `Debug`, nor in any source (#261).
    assert!(std::error::Error::source(&database).is_some());
    let shown = rendered(&database);
    assert!(!shown.contains("alice"), "{shown}");

    let query = super::AuditLogQueryError::from(aster_forge_db::DbError::from(
        sea_orm::DbErr::Custom("duplicate key (entity_name)=(alice)".to_owned()),
    ));
    assert_eq!(query.to_string(), "the audit log query failed");
    assert!(std::error::Error::source(&query).is_some());
    let shown = rendered(&query);
    assert!(!shown.contains("alice"), "{shown}");
}

/// A replay folds records repeating a key with the same content into one entry, whatever the
/// time each was accepted (the first one's is kept), and refuses a key repeated with any other
/// content before the database is touched; distinct keys stay distinct, in record order.
#[test]
fn a_batch_folds_repeated_keys_and_refuses_different_content() {
    let first = AuditLogCreate {
        details: Some("{}".to_owned()),
        ..request()
    };
    let base = || first.clone();
    let other = AuditLogCreate {
        idempotency_key: key("other"),
        ..base()
    };
    let batch = StoredBatch::of_records(&[
        record(base(), 0),
        record(base(), 5),
        record(other.clone(), 7),
        record(base(), 9),
    ])
    .expect("one entry per key");
    assert_eq!(batch.outcome().entries, 2);
    let keys: Vec<&str> = batch
        .entries
        .iter()
        .map(|entry| entry.request.idempotency_key.as_str())
        .collect();
    assert_eq!(
        keys,
        [
            base().idempotency_key.as_str(),
            other.idempotency_key.as_str()
        ]
    );
    assert_eq!(
        (batch.entries[0].created_at, batch.entries[1].created_at),
        (accepted(0), accepted(7)),
        "the first record of each key is stored, with its own time"
    );

    let changes: [fn(&mut AuditLogCreate); 8] = [
        |r| r.user_id += 1,
        |r| {
            r.action.pop();
        },
        |r| {
            r.entity_type.pop();
        },
        |r| r.entity_id = Some(1),
        |r| r.entity_name = None,
        |r| r.details = Some("[]".to_owned()),
        |r| r.ip_address = None,
        |r| r.user_agent = None,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut different = base();
        change(&mut different);
        let error = StoredBatch::of_requests(vec![base(), different])
            .err()
            .unwrap_or_else(|| panic!("change {index} was folded into the first request"));
        assert!(
            matches!(error, AuditLogStoreError::IdempotencyConflict),
            "change {index}: {error:?}"
        );
    }
    assert_eq!(
        StoredBatch::of_records(&[])
            .expect("empty")
            .outcome()
            .entries,
        0,
        "an empty batch has no entries"
    );
}

/// The conflict names no key and no value.
#[test]
fn the_conflict_text_is_fixed() {
    assert_eq!(
        AuditLogStoreError::IdempotencyConflict.to_string(),
        "the audit log idempotency key is already used by a different request"
    );
}

/// Chunks never pass the backend's bind-parameter limit: every column of a row counts, every
/// entry lands in exactly one chunk, in order, and only the last chunk is short.
#[test]
fn chunks_stay_within_the_bind_parameter_limit() {
    use sea_orm::{DatabaseBackend, Iterable};

    let columns = super::entity::Column::iter().count();
    for backend in [
        DatabaseBackend::Sqlite,
        DatabaseBackend::Postgres,
        DatabaseBackend::MySql,
    ] {
        let limit = aster_forge_db::bind_limit::max_bind_parameters(backend);
        let rows = limit / columns;
        for count in [0, 1, rows - 1, rows, rows + 1, 2 * rows + 1] {
            let requests: Vec<AuditLogCreate> = (0..count)
                .map(|index| AuditLogCreate {
                    idempotency_key: key(&format!("chunk:{index}")),
                    entity_name: None,
                    details: None,
                    user_agent: None,
                    ..request()
                })
                .collect();
            let chunks = StoredBatch::of_requests(requests.clone())
                .expect("valid")
                .into_chunks(backend);
            assert_eq!(chunks.len(), count.div_ceil(rows), "{backend:?} {count}");
            for (index, chunk) in chunks.iter().enumerate() {
                assert!(chunk.len() * columns <= limit, "{backend:?} {count}");
                if index + 1 < chunks.len() {
                    assert_eq!(chunk.len(), rows, "{backend:?} {count}: a full chunk");
                }
            }
            let keys: Vec<&str> = chunks
                .iter()
                .flatten()
                .map(|entry| entry.request.idempotency_key.as_str())
                .collect();
            let expected: Vec<&str> = requests
                .iter()
                .map(|request| request.idempotency_key.as_str())
                .collect();
            assert_eq!(
                keys, expected,
                "{backend:?} {count}: every entry once, in order"
            );
        }
    }
}

/// `AuditLogBatchError` shows no record value, key or driver text in `Debug` or `Display`, for
/// every variant of its error; the driver error stays reachable through `error`.
#[test]
fn batch_errors_show_no_values_or_driver_text() {
    use super::AuditLogBatchError;

    let request = AuditLogCreate {
        idempotency_key: key("secret-key"),
        entity_name: Some("alice-secret".to_owned()),
        details: Some(r#"{"token":"s3cr3t"}"#.to_owned()),
        ..request()
    };
    let record = record(request, 0);
    let errors = [
        AuditLogStoreError::Database(aster_forge_db::DbError::Inferred {
            kind: aster_forge_db::DatabaseErrorKind::UniqueConstraint,
            what: "duplicate key value (entity_name)=(alice-secret) secret-key",
        }),
        AuditLogStoreError::IdempotencyConflict,
        AuditLogStoreError::InvalidEntry {
            field: AuditLogField::Details,
            problem: AuditLogFieldProblem::ContainsNul,
        },
    ];
    let expected = [
        "AuditLogBatchError { error: Database { kind: Some(UniqueConstraint), retryable: false, \
         commit_outcome_unknown: false, .. }, unconfirmed: 2 }",
        "AuditLogBatchError { error: IdempotencyConflict, unconfirmed: 2 }",
        "AuditLogBatchError { error: InvalidEntry { field: Details, problem: ContainsNul }, \
         unconfirmed: 2 }",
    ];
    for (error, expected) in errors.into_iter().zip(expected) {
        let failure = AuditLogBatchError {
            error,
            unconfirmed: vec![record.clone(), record.clone()],
        };
        let shown = format!("{failure:?}");
        assert_eq!(shown, expected);
        let displayed = failure.to_string();
        assert_eq!(
            displayed,
            "an audit log batch stopped with 2 records unconfirmed"
        );
        for secret in ["alice-secret", "secret-key", "s3cr3t"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
    let failure = AuditLogBatchError {
        error: AuditLogStoreError::Database(aster_forge_db::DbError::from(sea_orm::DbErr::Custom(
            "driver text (alice-secret)".to_owned(),
        ))),
        unconfirmed: Vec::new(),
    };
    // The driver text stays inside the `DriverError`: no `Debug` or source prints it (#305); only
    // the never-log accessor returns it.
    let shown = rendered(&failure);
    assert!(!shown.contains("alice-secret"), "{shown}");
    let AuditLogStoreError::Database(aster_forge_db::DbError::Driver(driver)) = &failure.error
    else {
        panic!("expected a driver error");
    };
    assert!(driver.driver().to_string().contains("alice-secret"));
}

/// Everything the error prints: its `Debug` and the `Display` of every error in its chain.
fn rendered(error: &(dyn std::error::Error + 'static)) -> String {
    let mut shown = format!("{error:?}");
    let mut next = Some(error);
    while let Some(error) = next {
        shown.push('\n');
        shown.push_str(&error.to_string());
        next = error.source();
    }
    shown
}

/// `AuditLogBatchError`, which `create_many` returns by value, fits the workspace's
/// `large-error-threshold` (clippy.toml, raised to 160 bytes for it under #394).
#[test]
fn the_batch_error_fits_the_large_error_threshold() {
    let size = std::mem::size_of::<super::AuditLogBatchError>();
    assert!(size <= 160, "AuditLogBatchError is {size} bytes");
}

/// The retention cutoff is the reading minus the retention; one reaching back to the Unix epoch
/// or before (or past `chrono`'s range) is `None`, so the delete touches nothing.
#[test]
fn the_retention_cutoff_stops_at_the_epoch() {
    let now = Utc.with_ymd_and_hms(2027, 1, 15, 8, 0, 0).unwrap();
    assert_eq!(
        retention_cutoff(now, std::time::Duration::from_hours(24)),
        Some(Utc.with_ymd_and_hms(2027, 1, 14, 8, 0, 0).unwrap())
    );
    assert_eq!(retention_cutoff(now, std::time::Duration::ZERO), Some(now));
    let since_epoch = (now - chrono::DateTime::UNIX_EPOCH)
        .to_std()
        .expect("after the epoch");
    assert_eq!(retention_cutoff(now, since_epoch), None);
    assert_eq!(retention_cutoff(now, std::time::Duration::MAX), None);
}
