//! The CSV export on real `PostgreSQL`: ids are allocated before commit, so a row with a smaller
//! id can commit after the export took its snapshot. The export runs every query in one read
//! snapshot, so such a row never appears and the streamed count equals the snapshot total.
#![cfg(all(feature = "database-container-tests", feature = "csv-export"))]

use aster_forge_audit::csv_export::{
    AUDIT_CSV_BASE_COLUMNS, AuditCsvBaseRows, AuditCsvExport, AuditCsvExportOptions,
};
use aster_forge_db::DbError;
use aster_forge_db::audit_log::{
    AuditLogCreate, AuditLogFilters, AuditLogOrder, record_audit_logs, record_audit_logs_in,
};
use aster_forge_db::transaction::with_transaction;
use aster_forge_test::{postgres::PostgresTestContainer, suite::TestContainerSuite};
use chrono::Utc;
use sea_orm::DatabaseConnection;
use tokio::sync::Notify;

fn record(name: &str) -> AuditLogCreate {
    AuditLogCreate {
        user_id: 1,
        action: "export_test".to_owned(),
        entity_type: "test".to_owned(),
        entity_id: None,
        entity_name: Some(name.to_owned()),
        details: None,
        ip_address: None,
        user_agent: None,
        created_at: Utc::now(),
        correlation_id: None,
    }
}

async fn migrate(db: &DatabaseConnection) {
    use sea_orm_migration::MigratorTrait;
    aster_forge_db_migration::ForgeMigrator::up(db, None)
        .await
        .unwrap();
}

async fn export_rows(db: &DatabaseConnection) -> (u64, Vec<String>) {
    let mut export = AuditCsvExport::prepare(
        db.clone(),
        AuditLogFilters::default(),
        AuditLogOrder::default(),
        AuditCsvBaseRows::new(AUDIT_CSV_BASE_COLUMNS, |_| false),
        AuditCsvExportOptions::default(),
    )
    .await
    .unwrap();
    let total = export.total();
    let mut lines = Vec::new();
    while let Some(chunk) = export.next_chunk().await.unwrap() {
        lines.extend(String::from_utf8(chunk).unwrap().lines().map(str::to_owned));
    }
    assert_eq!(export.streamed(), total);
    (total, lines.into_iter().skip(1).collect())
}

/// A smaller id that commits after the snapshot does not leak into the export.
async fn late_lower_id_is_excluded(db: &DatabaseConnection) {
    let inserted = Notify::new();
    let release = Notify::new();
    let committed = Notify::new();
    let late = async {
        let result = with_transaction(db, async |txn| {
            record_audit_logs_in(txn, vec![record("late-lower-id")]).await?;
            inserted.notify_one();
            release.notified().await;
            Ok::<_, DbError>(())
        })
        .await;
        committed.notify_one();
        result
    };
    let export = async {
        inserted.notified().await;
        // A higher id commits while the lower one is still open.
        record_audit_logs(db, vec![record("committed-higher-id")])
            .await
            .unwrap();
        let mut export = AuditCsvExport::prepare(
            db.clone(),
            AuditLogFilters::default(),
            AuditLogOrder::default(),
            AuditCsvBaseRows::new(AUDIT_CSV_BASE_COLUMNS, |_| false),
            AuditCsvExportOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(export.total(), 1);
        // The lower id commits after the snapshot, before any page is read.
        release.notify_one();
        committed.notified().await;
        let mut lines = Vec::new();
        while let Some(chunk) = export.next_chunk().await.unwrap() {
            lines.extend(String::from_utf8(chunk).unwrap().lines().map(str::to_owned));
        }
        (export.total(), export.streamed(), lines)
    };
    let (late, (total, streamed, lines)) = tokio::join!(late, export);
    late.unwrap();
    assert_eq!((total, streamed), (1, 1));
    assert_eq!(
        lines.len(),
        2,
        "header plus the one snapshot row: {lines:?}"
    );
    assert!(lines[1].contains("committed-higher-id"), "{lines:?}");
    // Control: once committed, a new export sees both.
    let (total, rows) = export_rows(db).await;
    assert_eq!(total, 2);
    assert_eq!(rows.len(), 2);
}

#[tokio::test]
async fn postgres_export_reads_one_consistent_snapshot() {
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("asterforge-audit-csv")).await;
    let fixture = container
        .create_database(&format!("audit_csv_{}", uuid::Uuid::new_v4().simple()))
        .await;
    let db = fixture.connect().await;
    migrate(&db).await;
    late_lower_id_is_excluded(&db).await;
    db.close().await.unwrap();
    fixture.cleanup().await;
}
