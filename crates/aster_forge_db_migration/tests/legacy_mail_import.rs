//! The legacy `mail_outbox` import drops `processing` rows and copies every other status
//! unchanged, with the newer Forge columns left `NULL`. The count check excludes the dropped rows,
//! and the import logs how many it dropped.

use aster_forge_db_migration::ForgeMigrator;
use aster_forge_db_migration::legacy::{self, LegacyImport, LegacyImportOutcome};
use aster_forge_mail::MailOutboxStatus;
use chrono::{TimeZone, Utc};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement};

const COLUMNS: &[&str] = &[
    "id",
    "template_code",
    "to_address",
    "to_name",
    "payload_json",
    "status",
    "attempt_count",
    "next_attempt_at",
    "processing_started_at",
    "sent_at",
    "last_error",
    "created_at",
    "updated_at",
];

/// Every status a legacy table can hold, `processing` included.
const STATUSES: [MailOutboxStatus; 6] = [
    MailOutboxStatus::Pending,
    MailOutboxStatus::Retry,
    MailOutboxStatus::Processing,
    MailOutboxStatus::Sent,
    MailOutboxStatus::Failed,
    MailOutboxStatus::Superseded,
];

async fn rows(db: &DatabaseConnection, table: &str, columns: &[&str]) -> Vec<Vec<Option<String>>> {
    let select = columns
        .iter()
        .map(|column| format!("CAST(\"{column}\" AS TEXT)"))
        .collect::<Vec<_>>()
        .join(", ");
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT {select} FROM {table} ORDER BY id"),
    ))
    .await
    .expect("rows")
    .iter()
    .map(|row| {
        (0..columns.len())
            .map(|index| row.try_get_by_index::<Option<String>>(index).expect("text"))
            .collect()
    })
    .collect()
}

async fn seed(db: &DatabaseConnection) {
    let backend = db.get_database_backend();
    db.execute(&legacy::create_mail_outbox_table(backend))
        .await
        .expect("legacy table");
    let at = |seconds: i64| {
        Utc.timestamp_opt(1_780_000_000 + seconds, 123_000)
            .single()
            .expect("timestamp")
    };
    let mut insert = Query::insert();
    insert
        .into_table(Alias::new("mail_outbox"))
        .columns(COLUMNS.iter().map(|column| Alias::new(*column)));
    for (id, status) in (10_i64..).zip(STATUSES) {
        let finished = matches!(status, MailOutboxStatus::Sent | MailOutboxStatus::Failed);
        insert.values_panic([
            id.into(),
            "login_email_code".into(),
            format!("{}@example.com", status.as_str()).into(),
            Some(format!("Name {id}")).into(),
            format!("{{\"id\":{id}}}").into(),
            status.as_str().into(),
            2_i32.into(),
            at(id).into(),
            (status == MailOutboxStatus::Processing)
                .then(|| at(id + 1))
                .into(),
            (status == MailOutboxStatus::Sent)
                .then(|| at(id + 2))
                .into(),
            finished.then(|| format!("error {id}")).into(),
            at(0).into(),
            at(id + 3).into(),
        ]);
    }
    db.execute(&insert).await.expect("seed");
}

#[tokio::test]
async fn processing_rows_are_dropped_and_every_other_row_is_identical() {
    assert_eq!(MailOutboxStatus::Processing.as_str(), "processing");
    let db = Database::connect("sqlite::memory:").await.expect("sqlite");
    ForgeMigrator::up(&db, None).await.expect("forge tables");
    seed(&db).await;
    let before = rows(&db, "mail_outbox", COLUMNS).await;
    assert_eq!(before.len(), STATUSES.len());

    let logs = aster_forge_test::logs::CapturedLogs::default();
    let outcome = logs
        .capture_future(async {
            let manager = SchemaManager::new(&db);
            LegacyImport::mail_outbox().run(&manager).await
        })
        .await
        .expect("import");
    // Five kept rows inserted: the count check is source minus processing.
    assert_eq!(
        outcome,
        LegacyImportOutcome::Imported {
            inserted: 5,
            already_present: 0,
        }
    );
    let text = logs.text();
    assert!(
        text.contains("INFO") && text.contains("dropped=1") && text.contains("inserted=5"),
        "{text}"
    );

    let expected: Vec<_> = before
        .into_iter()
        .filter(|row| row[5].as_deref() != Some("processing"))
        .collect();
    assert_eq!(
        rows(&db, "aster_forge_mail_outbox", COLUMNS).await,
        expected
    );
    // Legacy rows are never superseded, carry no correlation id and no claim.
    let forge_only = rows(
        &db,
        "aster_forge_mail_outbox",
        &["supersede_key", "correlation_id", "claim_token"],
    )
    .await;
    assert!(
        forge_only.iter().all(|row| row.iter().all(Option::is_none)),
        "{forge_only:?}"
    );
    assert!(
        !SchemaManager::new(&db)
            .has_table("mail_outbox")
            .await
            .expect("table check"),
        "the legacy table is dropped, processing rows with it"
    );
    // A rerun finds no legacy table.
    assert_eq!(
        LegacyImport::mail_outbox()
            .run(&SchemaManager::new(&db))
            .await
            .expect("rerun"),
        LegacyImportOutcome::NoLegacyTable
    );
}
