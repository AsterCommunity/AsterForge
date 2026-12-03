//! Store logic that needs no database: page slicing and request validation. The store's
//! queries run against real databases in `tests/audit_table.rs`.

use chrono::{TimeZone, Utc};

use super::entity::Model;
use super::{AuditLogCreate, AuditLogCursorSlice, AuditLogEntry};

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
        let slice = AuditLogCursorSlice::from_overfetch(models(fetched), 7, limit)
            .expect("slice of a page");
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
        details: None,
        ip_address: Some("i".repeat(128)),
        user_agent: Some("u".repeat(512)),
        created_at: Utc::now(),
    }
}

/// A named change to a valid request.
type Change = (&'static str, fn(&mut AuditLogCreate));

/// Every limit admits its exact length and refuses one byte more; empty or blank required
/// fields and a negative actor are refused.
#[test]
fn validation_accepts_each_limit_and_refuses_one_more() {
    assert!(request().validate().is_ok(), "every field at its limit");
    let over: [Change; 5] = [
        ("action", |r| r.action.push('x')),
        ("entity type", |r| r.entity_type.push('x')),
        ("entity name", |r| {
            r.entity_name.as_mut().expect("set").push('x');
        }),
        ("ip address", |r| {
            r.ip_address.as_mut().expect("set").push('x');
        }),
        ("user agent", |r| {
            r.user_agent.as_mut().expect("set").push('x');
        }),
    ];
    for (field, grow) in over {
        let mut record = request();
        grow(&mut record);
        let error = record.validate().expect_err(field);
        assert!(!error.is_retryable(), "{field}: {error}");
        assert!(error.to_string().contains(field), "{field}: {error}");
    }
    let refused: [Change; 5] = [
        ("empty action", |r| r.action.clear()),
        ("blank action", |r| r.action = " \t".to_owned()),
        ("empty entity type", |r| r.entity_type.clear()),
        ("blank entity type", |r| r.entity_type = " ".to_owned()),
        ("negative user", |r| r.user_id = -1),
    ];
    for (case, change) in refused {
        let mut record = request();
        change(&mut record);
        assert!(record.validate().is_err(), "{case}");
    }
    let mut system = request();
    system.user_id = 0;
    assert!(system.validate().is_ok(), "user 0 is the system actor");
}
