use chrono::{Duration, TimeZone, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection};

use super::{
    AUDIT_CSV_BASE_COLUMNS, AuditCsvBaseRows, AuditCsvCell, AuditCsvColumn, AuditCsvExport,
    AuditCsvExportError, AuditCsvExportOptions, AuditCsvRows, CSV_FORMULA_PREFIXES,
    UTF8_BYTE_ORDER_MARK, neutralize_csv_formula, parse_redacted_details, redact_json_keys,
    write_csv_record,
};
use aster_forge_db::audit_log::{
    AuditLogCreate, AuditLogEntry, AuditLogFilters, AuditLogOrder, AuditLogSort, record_audit_logs,
};
use aster_forge_db::sort::SortOrder;
use aster_forge_utils::correlation::CorrelationId;

fn encode(cells: &[AuditCsvCell]) -> String {
    let mut out = Vec::new();
    write_csv_record(&mut out, cells);
    String::from_utf8(out).unwrap()
}

fn text(value: &str) -> String {
    encode(&[AuditCsvCell::Text(value.to_string())])
}

#[test]
fn every_formula_prefix_is_neutralized() {
    for prefix in CSV_FORMULA_PREFIXES {
        let value = format!("{prefix}SUM(A1:A9)");
        assert_eq!(
            neutralize_csv_formula(&value),
            format!("'{value}"),
            "{prefix:?}"
        );
    }
    // Every prefix the issue names, spelled out.
    for value in [
        "=1+1",
        "+1",
        "-1",
        "@SUM(1)",
        "\t=1",
        "\r=1",
        "\n=1",
        " =1",
        "  +1",
        "\u{3000}=1",
    ] {
        assert!(neutralize_csv_formula(value).starts_with('\''), "{value:?}");
    }
    for safe in [
        "",
        "ordinary",
        "a=1",
        "1-2",
        "'=already",
        "user@example.com",
        "10.0.0.1",
    ] {
        assert_eq!(neutralize_csv_formula(safe), safe, "{safe:?}");
    }
}

#[test]
fn text_cells_are_quoted_escaped_and_neutralized() {
    assert_eq!(text("plain"), "plain\n");
    assert_eq!(text("a,b"), "\"a,b\"\n");
    assert_eq!(text("say \"hi\""), "\"say \"\"hi\"\"\"\n");
    assert_eq!(text("line 1\nline 2"), "\"line 1\nline 2\"\n");
    assert_eq!(text("cr\rlf"), "\"cr\rlf\"\n");
    // Neutralized first, then quoted because of the comma.
    assert_eq!(
        text("=HYPERLINK(\"x\",\"y\")"),
        "\"'=HYPERLINK(\"\"x\"\",\"\"y\"\")\"\n"
    );
    // A leading carriage return is both neutralized and quoted.
    assert_eq!(text("\r=1"), "\"'\r=1\"\n");
    assert_eq!(text("\t=1"), "\"'\t=1\"\n");
    assert_eq!(text(" =1"), "' =1\n");
    assert_eq!(text("\n=1"), "\"'\n=1\"\n");
    assert_eq!(text("猫 👋 ＝1"), "猫 👋 ＝1\n");
    assert_eq!(text("＝1"), "'＝1\n");
}

/// Semicolon and tab are field separators in some spreadsheet locales: a cell containing them is
/// quoted, so `Mozilla;=HYPERLINK(...)` cannot become a second cell holding a formula.
#[test]
fn locale_separators_are_quoted() {
    assert_eq!(
        text("Mozilla;=HYPERLINK(\"x\")"),
        "\"Mozilla;=HYPERLINK(\"\"x\"\")\"\n"
    );
    assert_eq!(text("a\t=1"), "\"a\t=1\"\n");
    assert_eq!(text("a;b"), "\"a;b\"\n");
    assert_eq!(text("plain text"), "plain text\n");
}

#[test]
fn non_text_cells_are_never_prefixed() {
    let timestamp = Utc.with_ymd_and_hms(2026, 8, 20, 12, 0, 0).unwrap();
    assert_eq!(
        encode(&[
            AuditCsvCell::Integer(-5),
            AuditCsvCell::Empty,
            AuditCsvCell::Timestamp(timestamp),
            AuditCsvCell::Integer(i64::MIN),
            AuditCsvCell::Empty,
        ]),
        "-5,,2026-08-20T12:00:00.000Z,-9223372036854775808,\n"
    );
}

#[test]
fn json_redaction_is_recursive_and_predicate_driven() {
    let mut value = serde_json::json!({
        "password": "plain",
        "safe": 1,
        "nested": {"access_token": "t", "kept": "k"},
        "items": [{"secret": "s", "count": 2}]
    });
    redact_json_keys(&mut value, &|key| {
        ["password", "token", "secret"]
            .iter()
            .any(|needle| key.contains(needle))
    });
    assert_eq!(
        value,
        serde_json::json!({"safe": 1, "nested": {"kept": "k"}, "items": [{"count": 2}]})
    );
    assert_eq!(parse_redacted_details(None, 1, &|_| false), None);
    assert_eq!(
        parse_redacted_details(Some("not json"), 1, &|_| false),
        None,
        "invalid JSON is omitted, not exported raw"
    );
}

async fn db() -> DatabaseConnection {
    let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    migrate(&db).await;
    db
}

async fn migrate(db: &DatabaseConnection) {
    use sea_orm_migration::MigratorTrait;
    aster_forge_db_migration::ForgeMigrator::up(db, None)
        .await
        .unwrap();
}

fn row(index: i64) -> AuditLogCreate {
    let base = Utc.with_ymd_and_hms(2026, 8, 20, 12, 0, 0).unwrap();
    AuditLogCreate {
        user_id: index % 3,
        action: "user_login".to_string(),
        entity_type: if index % 2 == 0 { "user" } else { "team" }.to_string(),
        entity_id: Some(index),
        entity_name: Some(format!("=cmd|' /C calc'!A{index}")),
        details: Some(format!(
            "{{\"password\":\"p{index}\",\"note\":\"line\\nbreak, \\\"quoted\\\"\"}}"
        )),
        ip_address: Some("@SUM(1)".to_string()),
        user_agent: Some("agent\r\nnext".to_string()),
        created_at: base + Duration::seconds(index),
        correlation_id: (index == 1).then(|| CorrelationId::parse("req-1").unwrap()),
    }
}

fn base_rows() -> AuditCsvBaseRows {
    AuditCsvBaseRows::new(AUDIT_CSV_BASE_COLUMNS, |key| key.contains("password"))
}

async fn collect<M: AuditCsvRows>(export: &mut AuditCsvExport<M>) -> Vec<Vec<u8>>
where
    M::Error: std::fmt::Debug,
{
    let mut chunks = Vec::new();
    while let Some(chunk) = export.next_chunk().await.unwrap() {
        chunks.push(chunk);
    }
    chunks
}

#[tokio::test]
async fn empty_export_is_only_the_header() {
    let db = db().await;
    let mut export = AuditCsvExport::prepare(
        db,
        AuditLogFilters::default(),
        AuditLogOrder::default(),
        base_rows(),
        AuditCsvExportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(export.total(), 0);
    let chunks = collect(&mut export).await;
    assert_eq!(chunks.len(), 1);
    assert_eq!(
        String::from_utf8(chunks[0].clone()).unwrap(),
        "id,created_at,actor_user_id,action,entity_type,entity_id,entity_name,detail,ip_address,user_agent,correlation_id\n"
    );
    assert_eq!(export.next_chunk().await.unwrap(), None, "stays finished");
}

#[tokio::test]
async fn rows_are_escaped_redacted_and_parse_back() {
    let db = db().await;
    record_audit_logs(&db, vec![row(1), row(2)]).await.unwrap();
    let mut export = AuditCsvExport::prepare(
        db,
        AuditLogFilters::default(),
        AuditLogOrder {
            sort: AuditLogSort::Id,
            order: SortOrder::Asc,
        },
        base_rows(),
        AuditCsvExportOptions {
            byte_order_mark: true,
            ..AuditCsvExportOptions::default()
        },
    )
    .await
    .unwrap();
    let bytes: Vec<u8> = collect(&mut export).await.concat();
    assert!(bytes.starts_with(UTF8_BYTE_ORDER_MARK));
    let text = String::from_utf8(bytes[UTF8_BYTE_ORDER_MARK.len()..].to_vec()).unwrap();
    assert!(
        !text.contains("p1") && !text.contains("p2"),
        "redacted: {text}"
    );

    let records = parse_csv(&text);
    assert_eq!(records.len(), 3);
    assert!(records.iter().all(|record| record.len() == 11));
    let first = &records[1];
    assert_eq!(first[0], "1");
    assert_eq!(first[1], "2026-08-20T12:00:01.000Z");
    assert_eq!(first[6], "'=cmd|' /C calc'!A1");
    assert_eq!(first[7], "{\"note\":\"line\\nbreak, \\\"quoted\\\"\"}");
    assert_eq!(first[8], "'@SUM(1)");
    assert_eq!(first[9], "agent\r\nnext");
    assert_eq!(first[10], "req-1");
    assert_eq!(records[2][10], "");
    assert_eq!(export.streamed(), 2);
}

/// Minimal RFC 4180 reader for assertions (quoted fields, doubled quotes, embedded newlines).
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut records = Vec::new();
    let mut record = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if quoted {
            match character {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => quoted = false,
                other => field.push(other),
            }
            continue;
        }
        match character {
            '"' => quoted = true,
            ',' => record.push(std::mem::take(&mut field)),
            '\n' => {
                record.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut record));
            }
            other => field.push(other),
        }
    }
    records
}

#[tokio::test]
async fn row_limit_is_inclusive_and_checked_before_streaming() {
    let db = db().await;
    record_audit_logs(&db, (1..=3).map(row).collect())
        .await
        .unwrap();
    let at_limit = AuditCsvExport::prepare(
        db.clone(),
        AuditLogFilters::default(),
        AuditLogOrder::default(),
        base_rows(),
        AuditCsvExportOptions {
            max_rows: Some(3),
            ..AuditCsvExportOptions::default()
        },
    )
    .await;
    assert!(at_limit.is_ok());
    // An export holds its read snapshot (one connection) until it ends or is dropped.
    drop(at_limit);
    let over = AuditCsvExport::prepare(
        db,
        AuditLogFilters::default(),
        AuditLogOrder::default(),
        base_rows(),
        AuditCsvExportOptions {
            max_rows: Some(2),
            ..AuditCsvExportOptions::default()
        },
    )
    .await;
    assert!(matches!(
        over,
        Err(AuditCsvExportError::RowLimitExceeded {
            total: 3,
            max_rows: 2
        })
    ));
}

/// Counts the largest page the mapper ever sees, proving memory is bounded by the batch size.
struct CountingRows {
    inner: AuditCsvBaseRows,
    largest_page: usize,
    pages: usize,
}

#[async_trait::async_trait]
impl AuditCsvRows for CountingRows {
    type Error = std::convert::Infallible;

    fn headers(&self) -> Vec<String> {
        self.inner.headers()
    }

    async fn rows(
        &mut self,
        batch: &[AuditLogEntry],
    ) -> Result<Vec<Vec<AuditCsvCell>>, Self::Error> {
        self.largest_page = self.largest_page.max(batch.len());
        self.pages += 1;
        self.inner.rows(batch).await
    }
}

#[tokio::test]
async fn large_exports_stream_in_bounded_pages_in_order() {
    let db = db().await;
    for chunk in (0..2_500_i64).collect::<Vec<_>>().chunks(500) {
        record_audit_logs(&db, chunk.iter().map(|index| row(*index)).collect())
            .await
            .unwrap();
    }
    let mut export = AuditCsvExport::prepare(
        db,
        AuditLogFilters {
            entity_type: Some("user".to_string()),
            ..AuditLogFilters::default()
        },
        AuditLogOrder::default(),
        CountingRows {
            inner: AuditCsvBaseRows::new([AuditCsvColumn::Id, AuditCsvColumn::EntityType], |_| {
                false
            }),
            largest_page: 0,
            pages: 0,
        },
        AuditCsvExportOptions {
            batch_size: 100,
            ..AuditCsvExportOptions::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(export.total(), 1_250);
    let mut ids = Vec::new();
    let mut chunks = 0;
    while let Some(chunk) = export.next_chunk().await.unwrap() {
        chunks += 1;
        for line in String::from_utf8(chunk)
            .unwrap()
            .lines()
            .skip(usize::from(chunks == 1))
        {
            let (id, entity_type) = line.split_once(',').unwrap();
            assert_eq!(entity_type, "user");
            ids.push(id.parse::<i64>().unwrap());
        }
    }
    assert_eq!(ids.len(), 1_250);
    assert!(ids.windows(2).all(|pair| pair[0] > pair[1]), "newest first");
    assert_eq!(export.rows.largest_page, 100);
    // 13 pages: 12 full pages plus a final partial page of 50 rows; no extra empty query.
    assert_eq!(export.rows.pages, 13);
    assert_eq!(chunks, 14);
}

struct BrokenRows(usize);

#[async_trait::async_trait]
impl AuditCsvRows for BrokenRows {
    type Error = &'static str;

    fn headers(&self) -> Vec<String> {
        vec!["a".to_string(), "b".to_string()]
    }

    async fn rows(
        &mut self,
        batch: &[AuditLogEntry],
    ) -> Result<Vec<Vec<AuditCsvCell>>, Self::Error> {
        match self.0 {
            0 => Err("lookup failed"),
            1 => Ok(batch.iter().map(|_| vec![AuditCsvCell::Empty]).collect()),
            _ => Ok(Vec::new()),
        }
    }
}

#[tokio::test]
async fn mapper_failures_and_contract_violations_are_structured() {
    let db = db().await;
    record_audit_logs(&db, vec![row(1)]).await.unwrap();
    for (mode, check) in [
        (
            0,
            (|error: &AuditCsvExportError<&'static str>| {
                matches!(error, AuditCsvExportError::Rows("lookup failed"))
            }) as fn(&AuditCsvExportError<&'static str>) -> bool,
        ),
        (1, |error| {
            matches!(
                error,
                AuditCsvExportError::ColumnMismatch {
                    expected: 2,
                    actual: 1
                }
            )
        }),
        (2, |error| {
            matches!(
                error,
                AuditCsvExportError::RowCountMismatch {
                    expected: 1,
                    actual: 0
                }
            )
        }),
    ] {
        let mut export = AuditCsvExport::prepare(
            db.clone(),
            AuditLogFilters::default(),
            AuditLogOrder::default(),
            BrokenRows(mode),
            AuditCsvExportOptions::default(),
        )
        .await
        .unwrap();
        assert!(export.next_chunk().await.unwrap().is_some(), "header");
        let error = export.next_chunk().await.expect_err("mapper error");
        assert!(check(&error), "{mode}: {error:?}");
    }
}

#[tokio::test]
async fn missing_forge_migration_is_reported_before_streaming() {
    let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    migrate(&db).await;
    db.execute_unprepared("DROP INDEX idx_aster_forge_audit_logs_correlation_created_id")
        .await
        .unwrap();
    db.execute_unprepared("ALTER TABLE aster_forge_audit_logs DROP COLUMN correlation_id")
        .await
        .unwrap();
    let error = AuditCsvExport::prepare(
        db,
        AuditLogFilters::default(),
        AuditLogOrder::default(),
        base_rows(),
        AuditCsvExportOptions::default(),
    )
    .await
    .err()
    .expect("old schema");
    assert!(matches!(error, AuditCsvExportError::Database(ref db) if db.is_schema_outdated()));
}
