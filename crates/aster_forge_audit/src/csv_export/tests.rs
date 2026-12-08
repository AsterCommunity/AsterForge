use aster_forge_utils::csv::{CsvCell, write_record};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use chrono::{DateTime, Utc};

use super::AuditLogColumn;
use crate::{AuditLogEntry, AuditLogTruncation};

const COLUMNS: [AuditLogColumn; 10] = [
    AuditLogColumn::Id,
    AuditLogColumn::CreatedAt,
    AuditLogColumn::UserId,
    AuditLogColumn::Action,
    AuditLogColumn::EntityType,
    AuditLogColumn::EntityId,
    AuditLogColumn::EntityName,
    AuditLogColumn::IpAddress,
    AuditLogColumn::UserAgent,
    AuditLogColumn::Truncated,
];

fn entry() -> AuditLogEntry {
    AuditLogEntry {
        id: 12,
        idempotency_key: IdempotencyKey::parse("secret-key").expect("key"),
        user_id: 0,
        action: "user_login".to_owned(),
        entity_type: "user".to_owned(),
        entity_id: Some(-3),
        entity_name: Some("=cmd|' /C calc'!A0".to_owned()),
        details: Some(r#"{"password":"hunter2"}"#.to_owned()),
        ip_address: Some("@SUM(1)".to_owned()),
        user_agent: Some("Mozilla/5.0 (X11; Linux x86_64)".to_owned()),
        truncated: AuditLogTruncation {
            user_agent: Some(2_048),
            ..AuditLogTruncation::default()
        },
        created_at: DateTime::<Utc>::from_timestamp(1_787_227_200, 123_456_000).expect("time"),
    }
}

fn row(entry: &AuditLogEntry) -> String {
    let mut out = Vec::new();
    write_record(&mut out, COLUMNS.iter().map(|column| column.cell(entry)));
    String::from_utf8(out).expect("utf-8")
}

/// The value format of every Forge column: integers as integers, the time in UTC with
/// milliseconds, text neutralized and quoted, and neither the key, the digest nor the details.
#[test]
fn forge_columns_have_a_stable_format() {
    let entry = entry();
    assert_eq!(
        row(&entry),
        "12,2026-08-20T12:00:00.123Z,0,user_login,user,-3,'=cmd|' /C calc'!A0,'@SUM(1),\
         Mozilla/5.0 (X11; Linux x86_64),\"{\"\"user_agent\"\":2048}\"\r\n"
    );
    assert!(!row(&entry).contains("secret-key"));
    assert!(!row(&entry).contains("hunter2"));
}

/// Optional columns are empty when the entry has no value.
#[test]
fn absent_values_are_empty_cells() {
    let entry = AuditLogEntry {
        entity_id: None,
        entity_name: None,
        ip_address: None,
        user_agent: None,
        truncated: AuditLogTruncation::default(),
        ..entry()
    };
    for column in [
        AuditLogColumn::EntityId,
        AuditLogColumn::EntityName,
        AuditLogColumn::IpAddress,
        AuditLogColumn::UserAgent,
        AuditLogColumn::Truncated,
    ] {
        assert_eq!(column.cell(&entry), CsvCell::Empty, "{column:?}");
    }
}
