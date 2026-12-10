//! Adopting the legacy mail outbox table.

use super::*;

/// The product error of the dispatch test: a store failure or a failed delivery.
#[derive(Debug, thiserror::Error)]
pub(super) enum TestDispatchError {
    #[error(transparent)]
    Store(#[from] MailOutboxStoreError),
    #[error("smtp down")]
    Delivery,
    #[error(transparent)]
    Send(MailDeliveryError),
}

/// A shipped product migration creating the legacy table with the frozen builders.
struct LegacyMailOutbox;

impl MigrationName for LegacyMailOutbox {
    fn name(&self) -> &'static str {
        "m20260101_000001_mail_outbox"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for LegacyMailOutbox {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(legacy::create_mail_outbox_table(
                manager.get_database_backend(),
            ))
            .await?;
        for index in [
            legacy::create_mail_outbox_due_index(),
            legacy::create_mail_outbox_processing_index(),
            legacy::create_mail_outbox_sent_at_index(),
        ] {
            manager.create_index(index).await?;
        }
        Ok(())
    }
}

/// The adoption migration.
struct ImportMailOutbox;

impl MigrationName for ImportMailOutbox {
    fn name(&self) -> &'static str {
        "m20261204_000001_import_mail_outbox"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for ImportMailOutbox {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::import().run(manager).await?;
        Ok(())
    }
}

struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyMailOutbox)]
    }
}

struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyMailOutbox), Box::new(ImportMailOutbox)]
    }
}

async fn adopt(
    db: &DatabaseConnection,
) -> Result<aster_forge_db::schema::ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<Adopted>(
        db,
        ForgeMigrations::new().extend(migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
}

/// A fresh install: the legacy migration creates an empty table, the import drops it, and the
/// first row gets id 1.
pub(super) async fn adoption_on_a_fresh_install(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = adopt(&db).await.expect("fresh install");
    assert!(!has_table(&db, "mail_outbox").await);
    let store = MailOutboxStore::connect_with(&ready, instance()).expect("store");
    assert_eq!(
        enqueue(&store, &db, request("first@example.com"))
            .await
            .expect("write")
            .created()
            .id,
        1
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Imported rows carry the key `legacy:<id>` and the digest of the row as imported: the same
/// request under that key finds the row, any other request conflicts.
async fn imported_rows_keep_their_requests(store: &MailOutboxStore, db: &DatabaseConnection) {
    for id in [3, 7, 40] {
        assert_eq!(
            fresh_entry(db, id).await.idempotency_key,
            key(&format!("legacy:{id}"))
        );
    }
    let legacy_request = MailOutboxCreate {
        idempotency_key: key("legacy:3"),
        template_code: MailTemplateCode::new("login_email_code"),
        to_address: "legacy3@example.com".to_owned(),
        to_name: None,
        payload_json: StoredMailPayload::from("{}".to_owned()),
        supersede: MailSupersede::Never,
    };
    assert_eq!(
        enqueue(store, db, legacy_request.clone())
            .await
            .expect("the imported request"),
        MailOutboxCreateOutcome::AlreadyPresent(fresh_entry(db, 3).await)
    );
    assert!(matches!(
        enqueue(
            store,
            db,
            MailOutboxCreate {
                to_address: "someone-else@example.com".to_owned(),
                ..legacy_request
            },
        )
        .await,
        Err(MailOutboxStoreError::IdempotencyConflict)
    ));
    assert_eq!(count_rows(db, TABLE).await, 3, "nothing written");
}

/// An upgrade moves pending, processing and sent rows with their ids, drops the legacy table, and
/// new rows get ids past the imported ones. An imported processing row has no claim deadline: its
/// dispatcher stopped before the hard cutover, so the first dispatch claims it at once.
pub(super) async fn adoption_moves_rows_and_ids(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    for (id, status) in [(3, "pending"), (7, "processing"), (40, "sent")] {
        let mut insert = Query::insert();
        insert
            .into_table(Alias::new("mail_outbox"))
            .columns(
                [
                    "id",
                    "template_code",
                    "to_address",
                    "payload_json",
                    "status",
                    "attempt_count",
                    "next_attempt_at",
                    "created_at",
                    "updated_at",
                ]
                .map(Alias::new),
            )
            .values_panic([
                i64::from(id).into(),
                "login_email_code".into(),
                format!("legacy{id}@example.com").into(),
                "{}".into(),
                status.into(),
                0.into(),
                at(i64::from(id), 7).into(),
                at(i64::from(id), 7).into(),
                at(i64::from(id), 7).into(),
            ]);
        db.execute(&insert).await.expect("seed legacy row");
    }
    let store = MailOutboxStore::connect_with(&adopt(&db).await.expect("adopt"), instance())
        .expect("store");
    assert!(!has_table(&db, "mail_outbox").await);
    assert_eq!(count_rows(&db, TABLE).await, 3);
    assert_eq!(
        store.count_active().await.expect("count"),
        1,
        "the pending row"
    );
    let processing = fresh_entry(&db, 7).await;
    assert_eq!(
        (processing.status, processing.claim_stale_at),
        (MailOutboxStatus::Processing, None),
        "an imported claim has no deadline"
    );
    imported_rows_keep_their_requests(&store, &db).await;
    // Imported rows start at state version 0, and the first claim fences them like any other.
    // The imported row's code, written by a product's enum, reads back and delivers unchanged.
    let delivered = std::sync::Mutex::new(Vec::new());
    let stats = store
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |delivery: Delivery| {
                delivered
                    .lock()
                    .expect("delivered")
                    .push((delivery.row().id, delivery.row().template_code.clone()));
                send(delivery)
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch the imported row");
    assert_eq!((stats.claimed, stats.sent), (2, 2));
    assert_eq!(
        *delivered.lock().expect("delivered"),
        [
            (3, MailTemplateCode::new("login_email_code")),
            (7, MailTemplateCode::new("login_email_code"))
        ]
    );
    let next = enqueue(&store, &db, request("after@example.com"))
        .await
        .expect("new row")
        .created()
        .id;
    assert!(next > 40, "new ids continue past the imported ones: {next}");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A legacy row whose derived key `legacy:<id>` is already taken by a row the store created is
/// refused before anything is written: the legacy table stays as it was (no column added), the
/// Forge row is unchanged.
pub(super) async fn adoption_refuses_a_taken_legacy_key(backend: Backend) {
    let (database, db) = backend.open().await;
    // The legacy schema and the Forge table, before the adoption migration runs.
    let store = MailOutboxStore::connect_with(
        &run_product_migrations::<PreAdoption>(
            &db,
            ForgeMigrations::new().extend(migrations()),
            &lock(),
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .expect("pre-adoption"),
        instance(),
    )
    .expect("store");
    let taken = enqueue(
        &store,
        &db,
        MailOutboxCreate {
            idempotency_key: key("legacy:7"),
            ..request("product@example.com")
        },
    )
    .await
    .expect("a product row under the legacy key")
    .created();
    let mut insert = Query::insert();
    insert
        .into_table(Alias::new("mail_outbox"))
        .columns(
            [
                "id",
                "template_code",
                "to_address",
                "payload_json",
                "status",
                "attempt_count",
                "next_attempt_at",
                "created_at",
                "updated_at",
            ]
            .map(Alias::new),
        )
        .values_panic([
            7_i64.into(),
            "login_email_code".into(),
            "legacy7@example.com".into(),
            "{}".into(),
            "pending".into(),
            0.into(),
            at(7, 0).into(),
            at(7, 0).into(),
            at(7, 0).into(),
        ]);
    db.execute(&insert).await.expect("seed legacy row");
    // The import a product's adoption migration runs, called directly to see its typed error.
    let error = legacy::import()
        .run(&SchemaManager::new(&db))
        .await
        .expect_err("the taken key is refused");
    assert!(
        matches!(
            &error,
            aster_forge_db_migration::legacy::LegacyImportError::Conflicts { key, rows: 1, .. }
                if key == &["idempotency_key".to_owned()]
        ),
        "{error:?}"
    );
    assert!(
        has_table(&db, "mail_outbox").await,
        "the legacy table stays"
    );
    let manager = SchemaManager::new(&db);
    for column in ["idempotency_key", "request_digest"] {
        assert!(
            !manager
                .has_column("mail_outbox", column)
                .await
                .expect("column check"),
            "the legacy table is never altered: {column}"
        );
    }
    assert_eq!(count_rows(&db, TABLE).await, 1);
    assert_eq!(fresh_entry(&db, taken.id).await, taken);
    db.close().await.expect("close");
    database.cleanup().await;
}
