//! Store logic that needs no database: page slicing and request validation. The store's
//! queries run against real databases in `tests/audit_table.rs`.

use chrono::{TimeZone, Utc};

use super::entity::Model;
use super::{
    AuditLogCreate, AuditLogCursorSlice, AuditLogEntry, AuditLogField, AuditLogFieldProblem,
    AuditLogStoreError,
};

fn model(id: i64) -> Model {
    Model {
        id,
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

fn models(count: i64) -> Vec<Model> {
    (1..=count).map(model).collect()
}

/// The query over-fetches one row: exactly `limit` rows is the last page, `limit + 1` rows is
/// cut to `limit` with another page after it.
#[test]
fn over_fetch_slices_at_the_limit() {
    for (fetched, limit, kept, has_more) in [
        (0, 1, 0, false),
        (1, 1, 1, false),
        (2, 1, 1, true),
        (199, 200, 199, false),
        (200, 200, 200, false),
        (201, 200, 200, true),
    ] {
        let slice = AuditLogCursorSlice::from_overfetch(models(fetched), 7, limit);
        assert_eq!(slice.items.len(), kept, "{fetched} rows, limit {limit}");
        assert_eq!(slice.has_more, has_more, "{fetched} rows, limit {limit}");
        assert_eq!(slice.total, 7);
        let ids: Vec<i64> = slice.items.iter().map(|item| item.id).collect();
        assert_eq!(
            ids,
            (1..=i64::try_from(kept).expect("small")).collect::<Vec<_>>()
        );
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
        user_id: 0,
        action: "a".repeat(64),
        entity_type: "t".repeat(64),
        entity_id: None,
        entity_name: Some("n".repeat(255)),
        details: Some("d".repeat(65_535)),
        ip_address: Some("i".repeat(128)),
        user_agent: Some("u".repeat(512)),
        created_at: Utc::now(),
    }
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

fn utc(text: &str) -> chrono::DateTime<Utc> {
    chrono::DateTime::parse_from_rfc3339(text)
        .expect("timestamp")
        .to_utc()
}

/// `created_at` is accepted exactly at 1000-01-01T00:00:00Z and 9999-12-31T23:59:59.999999Z
/// (`MySQL`'s `datetime(6)` range) and refused one microsecond outside either bound, and at
/// chrono's own extremes.
#[test]
fn created_at_is_limited_to_the_range_every_backend_stores() {
    let min = utc("1000-01-01T00:00:00Z");
    let max = utc("9999-12-31T23:59:59.999999Z");
    assert_eq!(
        min.timestamp_micros(),
        super::AUDIT_LOG_CREATED_AT_MIN_MICROS
    );
    assert_eq!(
        max.timestamp_micros(),
        super::AUDIT_LOG_CREATED_AT_MAX_MICROS
    );
    let one = chrono::Duration::microseconds(1);
    for (created_at, accepted) in [
        (min, true),
        (max, true),
        (min - one, false),
        (max + one, false),
        (chrono::DateTime::<Utc>::MIN_UTC, false),
        (chrono::DateTime::<Utc>::MAX_UTC, false),
    ] {
        let mut record = request();
        record.created_at = created_at;
        assert_eq!(
            record.invalid_field(),
            (!accepted).then_some((AuditLogField::CreatedAt, AuditLogFieldProblem::OutOfRange)),
            "{created_at}"
        );
    }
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
    let database = AuditLogStoreError::Database(aster_forge_db::DbError::database_operation(
        "duplicate key (entity_name)=(alice)",
    ));
    assert_eq!(
        database.to_string(),
        "the audit log database operation failed"
    );
    assert!(
        std::error::Error::source(&database)
            .expect("driver error")
            .to_string()
            .contains("alice")
    );
}
