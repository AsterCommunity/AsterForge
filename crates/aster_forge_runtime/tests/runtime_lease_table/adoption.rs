//! Adoption of the legacy `runtime_leases` table: discarded, or imported by `legacy::import()`.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A shipped product migration creating the legacy table (without `generation`).
struct LegacyRuntimeLeases;

impl MigrationName for LegacyRuntimeLeases {
    fn name(&self) -> &'static str {
        "m20260101_000001_runtime_leases"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for LegacyRuntimeLeases {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(legacy::create_runtime_leases_table(
                manager.get_database_backend(),
            ))
            .await
    }
}

/// The usual adoption migration: leases are short-lived, so the legacy table is discarded.
struct DiscardRuntimeLeases;

impl MigrationName for DiscardRuntimeLeases {
    fn name(&self) -> &'static str {
        "m20261204_000001_discard_runtime_leases"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for DiscardRuntimeLeases {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::import().discard(manager).await?;
        Ok(())
    }
}

struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyRuntimeLeases)]
    }
}

struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(LegacyRuntimeLeases),
            Box::new(DiscardRuntimeLeases),
        ]
    }
}

/// Seeds the legacy table with a lease `old-runtime` holds from `now` for 60 seconds.
async fn seed_legacy_lease(db: &DatabaseConnection, now: DateTime<Utc>) {
    let mut insert = Query::insert();
    insert
        .into_table(Alias::new("runtime_leases"))
        .columns(
            [
                "lease_id",
                "owner_id",
                "expires_at",
                "last_renewed_at",
                "created_at",
                "updated_at",
            ]
            .map(Alias::new),
        )
        .values_panic([
            LEASE.into(),
            "old-runtime".into(),
            (now + chrono::Duration::seconds(60)).into(),
            now.into(),
            now.into(),
            now.into(),
        ]);
    db.execute(&insert).await.expect("seed legacy lease");
}

/// Discarding drops the legacy table without copying: the next acquisition starts at generation
/// 1 even though the old owner's lease had not expired.
pub(super) async fn adoption_discards_the_legacy_leases(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    let now = utc("2026-06-01T12:00:00Z");
    seed_legacy_lease(&db, now).await;
    let (clock, process) = Leases::clock();
    let ready = run_product_migrations::<Adopted>(
        &db,
        ForgeMigrations::new().extend(migrations()),
        &lock(),
        process,
    )
    .await
    .expect("adopt");
    assert!(!has_table(&db, "runtime_leases").await);
    assert_eq!(count_rows(&db, TABLE).await, 0);
    assert_eq!(
        legacy::import()
            .discard(&SchemaManager::new(&db))
            .await
            .expect("discard again"),
        LegacyImportOutcome::NoLegacyTable,
        "a second discard finds nothing"
    );
    let store = Leases::connect(&ready, clock);
    assert_eq!(
        acquire(&store, "node-a", now, 30).await,
        acquired_by("node-a", 1, now, 30)
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Importing instead copies the lease without a `generation` column (the target's default 0), so
/// the old owner stays the holder and the next takeover gets generation 1. The copied owner text
/// (`old-runtime`) is not a runtime id: an acquisition stands by without owner details, and
/// `current_holder` reports the unreadable owner instead of hiding the lease (#988).
pub(super) async fn adoption_can_import_a_lease_without_generation(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    let now = utc("2026-06-01T12:00:00Z");
    seed_legacy_lease(&db, now).await;
    // The Forge table, with the product's history still holding only the legacy migration.
    let (clock, process) = Leases::clock();
    let ready = run_product_migrations::<PreAdoption>(
        &db,
        ForgeMigrations::new().extend(migrations()),
        &lock(),
        process,
    )
    .await
    .expect("forge table");
    let manager = SchemaManager::new(&db);
    assert_eq!(
        legacy::import().run(&manager).await.expect("import"),
        LegacyImportOutcome::Imported {
            inserted: 1,
            already_present: 0
        }
    );
    let store = Leases::connect(&ready, clock);
    store.clock.set(now);
    let error = store
        .store
        .current_holder(&LEASE_ID)
        .await
        .expect_err("a text owner is not a runtime id");
    assert!(matches!(
        error,
        RuntimeLeaseStoreError::StoredOwnerNotRuntimeId(_)
    ));
    assert_eq!(
        acquire(&store, "node-a", now, 30).await,
        RuntimeLeaseAcquire::Standby { owner: None },
        "the imported lease is held; its text owner has no typed details"
    );
    assert_eq!(
        acquire(&store, "node-a", now + chrono::Duration::seconds(61), 30).await,
        acquired_by("node-a", 1, now + chrono::Duration::seconds(61), 30)
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
