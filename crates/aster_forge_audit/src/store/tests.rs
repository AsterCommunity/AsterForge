//! Store logic that needs no database: entries, request validation and batch folding. The
//! store's queries run against real databases in `tests/audit_table.rs`.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use chrono::{TimeZone, Utc};

use aster_forge_utils::idempotency_key::IdempotencyKey;

use super::batch::StoredBatch;
use super::entity::{KeyColumn, Model, TruncationColumn};
use super::{
    AuditLogCreate, AuditLogEntry, AuditLogField, AuditLogFieldProblem, AuditLogStoreError,
    AuditLogTruncation, AuditRecord, retention_cutoff,
};
use super::{MIN_ALLOWED_PACKET, rows_per_statement};
use std::collections::HashSet;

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
        truncated: None,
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
    let truncated = AuditLogTruncation {
        details: Some(70_000),
        ..AuditLogTruncation::default()
    };
    row.truncated = TruncationColumn::of(truncated);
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
            truncated,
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

fn too_long(max_characters: usize) -> AuditLogFieldProblem {
    AuditLogFieldProblem::TooLong { max_characters }
}

/// Every field at its limit is accepted; every product-controlled field one character over its
/// limit, blank, with a NUL or negative is refused with exactly that field and problem, as `InvalidEntry` before any
/// database access.
#[test]
fn validation_refuses_every_field_and_problem_exactly() {
    assert!(request().validate().is_ok(), "every field at its limit");
    let mut system = request();
    system.user_id = 0;
    assert!(system.validate().is_ok(), "user 0 is the system actor");
    let cases: [Case; 9] = [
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
            |r| r.action = "a\0b".to_owned(),
            AuditLogField::Action,
            AuditLogFieldProblem::ContainsNul,
        ),
        (
            |r| r.entity_type = "\0".to_owned(),
            AuditLogField::EntityType,
            AuditLogFieldProblem::ContainsNul,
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

/// An optional text field, its limit in characters, and its original size once fitted.
type TextField = (
    usize,
    fn(&mut AuditLogCreate) -> &mut Option<String>,
    fn(&AuditLogTruncation) -> Option<u64>,
);

const TEXT_FIELDS: [TextField; 3] = [
    (255, |r| &mut r.entity_name, |t| t.entity_name),
    (128, |r| &mut r.ip_address, |t| t.ip_address),
    (512, |r| &mut r.user_agent, |t| t.user_agent),
];

/// `request` as the writer accepts it, and what fitting changed.
fn fitted(request: AuditLogCreate) -> (AuditLogCreate, AuditLogTruncation) {
    let record = record(request, 0);
    assert!(record.request().validate().is_ok());
    let again = AuditRecord::accepted(record.request().clone(), accepted(0));
    assert_eq!(again.request(), record.request(), "fitting is idempotent");
    assert!(again.truncated().is_empty());
    (record.request().clone(), record.truncated())
}

/// Text is cut after its limit in characters, never inside one, and marked with the size it had;
/// at the limit it is stored whole, unmarked.
#[test]
fn long_text_is_cut_at_a_character_and_marked() {
    for (limit, field, original) in TEXT_FIELDS {
        for (characters, cut) in [(limit, false), (limit + 1, true), (3 * limit, true)] {
            let mut long = request();
            *field(&mut long) = Some("\u{1D11E}".repeat(characters));
            let (mut fit, truncated) = fitted(long);
            assert_eq!(*field(&mut fit), Some("\u{1D11E}".repeat(limit)));
            assert_eq!(original(&truncated), cut.then_some(characters as u64));
            assert_eq!(truncated.is_empty(), !cut);
        }
    }
}

/// A cut text does not keep the memory of what was cut while the record waits.
#[test]
fn a_cut_text_gives_its_memory_back() {
    let mut long = request();
    long.user_agent = Some("u".repeat(1 << 20));
    let record = record(long, 0);
    let capacity = record.request().user_agent.as_ref().map(String::capacity);
    assert!(capacity.is_some_and(|bytes| bytes < 4_096), "{capacity:?}");
}

/// A NUL in any free text becomes U+FFFD and marks the entry.
#[test]
fn a_nul_in_free_text_is_replaced_and_marked() {
    for (_, field, original) in TEXT_FIELDS {
        let mut with_nul = request();
        *field(&mut with_nul) = Some("\0a\0".to_owned());
        let (mut fit, truncated) = fitted(with_nul);
        assert_eq!(field(&mut fit).as_deref(), Some("\u{FFFD}a\u{FFFD}"));
        assert_eq!(original(&truncated), Some(3));
    }
    let (fit, truncated) = fitted(AuditLogCreate {
        details: Some("\0".to_owned()),
        ..request()
    });
    assert_eq!(fit.details.as_deref(), Some("\u{FFFD}"));
    assert_eq!(truncated.details, Some(1));
}

/// Details over the limit, or grown over it by a replaced NUL, become a marker object.
#[test]
fn oversized_details_become_a_marker() {
    for (details, marker) in [
        ("d".repeat(65_535), None),
        ("d".repeat(65_536), Some(65_536)),
        (format!("\0{}", "d".repeat(65_534)), Some(65_535)),
    ] {
        let (fit, truncated) = fitted(AuditLogCreate {
            details: Some(details.clone()),
            ..request()
        });
        assert_eq!(truncated.details, marker);
        let stored = fit.details.expect("set");
        match marker {
            None => assert_eq!(stored, details),
            Some(bytes) => assert_eq!(
                serde_json::from_str::<serde_json::Value>(&stored).expect("JSON"),
                serde_json::json!({ "truncated": true, "original_bytes": bytes })
            ),
        }
    }
}

/// The stored form is a JSON object of the changed fields, and its largest value fits the column.
#[test]
fn the_truncation_column_holds_every_value() {
    assert_eq!(AuditLogTruncation::default().to_json(), None);
    let one = AuditLogTruncation {
        user_agent: Some(2_048),
        ..AuditLogTruncation::default()
    };
    assert_eq!(one.to_json().as_deref(), Some(r#"{"user_agent":2048}"#));
    let all = AuditLogTruncation {
        entity_name: Some(u64::MAX),
        details: Some(u64::MAX),
        ip_address: Some(u64::MAX),
        user_agent: Some(u64::MAX),
    };
    let json = all.to_json().expect("changed");
    assert!(json.len() <= super::AUDIT_LOG_TRUNCATED_MAX_CHARACTERS);
    assert_eq!(
        serde_json::from_str::<AuditLogTruncation>(&json).unwrap(),
        all
    );
}

/// The texts name the field and the rule; the database variant hides the driver text.
#[test]
fn error_texts_are_fixed() {
    assert_eq!(
        AuditLogStoreError::InvalidEntry {
            field: AuditLogField::EntityType,
            problem: too_long(64)
        }
        .to_string(),
        "audit log entity type must be at most 64 characters"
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
/// time each was accepted (the first one's is kept). A key repeated with any other content is
/// refused in an atomic batch, before the database is touched, and gets a derived key in a replay; distinct keys stay distinct, in record order.
#[test]
fn a_batch_folds_repeated_keys_and_separates_different_content() {
    let first = AuditLogCreate {
        details: Some("{}".to_owned()),
        ..request()
    };
    let base = || first.clone();
    let other = AuditLogCreate {
        idempotency_key: key("other"),
        ..base()
    };
    let batch = StoredBatch::of_records(
        &[
            record(base(), 0),
            record(base(), 5),
            record(other.clone(), 7),
            record(base(), 9),
        ],
        &HashSet::new(),
    )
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
    let mut derived_keys = HashSet::new();
    for (index, change) in changes.into_iter().enumerate() {
        let mut different = base();
        change(&mut different);
        let replay = [
            record(base(), 0),
            record(different.clone(), 1),
            record(different.clone(), 2),
        ];
        let batch = StoredBatch::of_records(&replay, &HashSet::new()).expect("separated");
        assert_eq!(
            (batch.outcome().entries, batch.outcome().key_conflicts),
            (2, 1)
        );
        let derived = batch.entries[1].request.idempotency_key.as_str();
        assert!(
            derived.starts_with("conflict:") && derived.len() == 73,
            "{derived}"
        );
        assert!(
            derived_keys.insert(derived.to_owned()),
            "change {index} shares its derived key with another content"
        );
        let again = StoredBatch::of_records(&replay, &HashSet::new()).expect("separated");
        assert_eq!(
            again.entries[1].request.idempotency_key.as_str(),
            derived,
            "every attempt"
        );
        let error = StoredBatch::of_requests(vec![base(), different])
            .err()
            .unwrap_or_else(|| panic!("change {index} was folded into the first request"));
        assert!(
            matches!(error, AuditLogStoreError::IdempotencyConflict),
            "change {index}: {error:?}"
        );
    }
    assert_eq!(
        StoredBatch::of_records(&[], &HashSet::new())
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
                .into_chunks(rows_per_statement(backend, None));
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

/// `MySQL`'s packet limit counts the largest possible row: the minimum fits one, the server's
/// 64 MiB default many, and the bind-parameter limit still caps the rest.
#[test]
fn rows_per_statement_fit_the_packet_limit() {
    use sea_orm::DatabaseBackend::MySql;

    let rows = |packet| rows_per_statement(MySql, Some(packet)).get();
    let unlimited = rows_per_statement(MySql, None).get();
    let row = MIN_ALLOWED_PACKET - 1_024;
    assert!((65_535..80_000).contains(&row), "{row}");
    assert_eq!(rows(MIN_ALLOWED_PACKET), 1);
    assert_eq!(rows(MIN_ALLOWED_PACKET + row - 1), 1);
    assert_eq!(rows(MIN_ALLOWED_PACKET + row), 2);
    assert_eq!(rows(0), 1, "refused at startup; never a batch of none");
    assert!((500..unlimited).contains(&rows(64 << 20)));
    assert_eq!(rows(u64::MAX), unlimited);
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
            field: AuditLogField::Action,
            problem: AuditLogFieldProblem::ContainsNul,
        },
    ];
    let expected = [
        "AuditLogBatchError { error: Database { kind: Some(UniqueConstraint), retryable: false, \
         outcome: \"rolled_back\", .. }, unconfirmed: 2 }",
        "AuditLogBatchError { error: IdempotencyConflict, unconfirmed: 2 }",
        "AuditLogBatchError { error: InvalidEntry { field: Action, problem: ContainsNul }, \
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
