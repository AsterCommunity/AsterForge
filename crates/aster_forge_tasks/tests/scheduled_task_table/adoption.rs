//! Adopting the legacy scheduled-task table.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A shipped product migration creating the legacy table with the frozen builders.
struct LegacyScheduledTasks;

impl MigrationName for LegacyScheduledTasks {
    fn name(&self) -> &'static str {
        "m20260101_000001_scheduled_tasks"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for LegacyScheduledTasks {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(legacy::create_scheduled_tasks_table(
                manager.get_database_backend(),
            ))
            .await?;
        manager
            .create_index(legacy::create_scheduled_tasks_namespace_name_unique_index())
            .await?;
        manager
            .create_index(legacy::create_scheduled_tasks_next_run_index())
            .await
    }
}

/// The adoption migration.
struct ImportScheduledTasks;

impl MigrationName for ImportScheduledTasks {
    fn name(&self) -> &'static str {
        "m20261204_000001_import_scheduled_tasks"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for ImportScheduledTasks {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::import(RENAMES).run(manager).await?;
        Ok(())
    }
}

struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyScheduledTasks)]
    }
}

struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(LegacyScheduledTasks),
            Box::new(ImportScheduledTasks),
        ]
    }
}

async fn adopt(
    db: &DatabaseConnection,
    clock: aster_forge_db::clock::Clock,
) -> Result<aster_forge_db::schema::ForgeReady, ForgeMigrationsError> {
    run_product_migrations::<Adopted>(
        db,
        ForgeMigrations::new().extend(migrations()),
        &lock(),
        clock,
    )
    .await
}

/// A fresh install: the legacy migration creates an empty table, the import drops it.
pub(super) async fn adoption_on_a_fresh_install(backend: Backend) {
    let (database, db) = backend.open().await;
    let (clock, process) = Tasks::clock();
    let ready = adopt(&db, process).await.expect("fresh install");
    assert!(!has_table(&db, "scheduled_tasks").await);
    Tasks::connect(&ready, clock)
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("write");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Inserts legacy rows `(task_id, namespace, task_name)`, all due at `next_run`.
async fn seed_legacy(
    db: &DatabaseConnection,
    rows: &[(&str, &str, &str)],
    next_run: DateTime<Utc>,
) {
    for (task_id, namespace, task_name) in rows {
        let mut insert = Query::insert();
        insert
            .into_table(Alias::new("scheduled_tasks"))
            .columns(
                [
                    "task_id",
                    "namespace",
                    "task_name",
                    "display_name",
                    "next_run_at",
                    "created_at",
                    "updated_at",
                ]
                .map(Alias::new),
            )
            .values_panic([
                (*task_id).into(),
                (*namespace).into(),
                (*task_name).into(),
                "Legacy cleanup".into(),
                next_run.into(),
                at(0, 0).into(),
                at(0, 0).into(),
            ]);
        db.execute(&insert).await.expect("seed legacy row");
    }
}

/// The legacy rows' ids, sorted.
async fn legacy_ids(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT task_id FROM scheduled_tasks ORDER BY task_id",
    ))
    .await
    .expect("legacy rows")
    .iter()
    .map(|row| row.try_get_by_index::<String>(0).expect("task_id"))
    .collect()
}

/// An upgrade moves the catalog to the reverse-DNS namespace with each task's next run and drops
/// the legacy table; the moved row is claimable under its new key at its kept schedule.
pub(super) async fn adoption_keeps_the_next_run(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    let next_run = at(100, 5);
    seed_legacy(
        &db,
        &[("aster_forge:cleanup", LEGACY_NAMESPACE, "cleanup")],
        next_run,
    )
    .await;
    let (clock, process) = Tasks::clock();
    let store = Tasks::connect(&adopt(&db, process).await.expect("adopt"), clock);
    assert!(!has_table(&db, "scheduled_tasks").await);
    assert_eq!(count_rows(&db, TABLE).await, 1);
    assert_eq!(
        column(&db, &KEY.id(), "namespace").await.as_deref(),
        Some("com.astercosm.forge.test")
    );
    assert!(
        store
            .at(next_run - chrono::Duration::microseconds(1))
            .claim_scheduled_task(request(&owner("runtime-a")))
            .await
            .expect("claim")
            .is_none()
    );
    let claim = store
        .at(next_run)
        .claim_scheduled_task(request(&owner("runtime-a")))
        .await
        .expect("claim")
        .expect("due at the imported next run");
    assert_eq!(claim.scheduled_at, next_run);
    assert_eq!(claim.key, KEY);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The legacy table with its rows, the Forge table empty: the product's history holds only the
/// legacy migration.
async fn legacy_only(db: &DatabaseConnection, rows: &[(&str, &str, &str)]) {
    run_product_migrations::<PreAdoption>(
        db,
        ForgeMigrations::new().extend(migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("forge table and legacy schema");
    // A test resetting the legacy table between cases recreates it with the shipped migration.
    if !has_table(db, "scheduled_tasks").await {
        LegacyScheduledTasks
            .up(&SchemaManager::new(db))
            .await
            .expect("legacy table");
    }
    seed_legacy(db, rows, at(100, 0)).await;
}

/// Seeds a fresh legacy table with `rows`, runs the import with `renames`, and checks it was
/// refused without changing anything.
async fn refused_import(
    db: &DatabaseConnection,
    rows: &[(&str, &str, &str)],
    renames: &[NamespaceRename],
) -> ScheduledTaskImportError {
    db.execute_sql("DROP TABLE IF EXISTS scheduled_tasks")
        .await
        .expect("reset legacy");
    legacy_only(db, rows).await;
    let before = legacy_ids(db).await;
    let error = legacy::import(renames)
        .run(&SchemaManager::new(db))
        .await
        .expect_err("refused");
    assert_eq!(
        legacy_ids(db).await,
        before,
        "the legacy rows are unchanged"
    );
    assert_eq!(count_rows(db, TABLE).await, 0, "nothing copied");
    error
}

/// Rows the renames cannot place are refused, all of them reported, and nothing changes: rows
/// in a namespace no rename maps, an invalid legacy name, and rows that two renames would fold
/// into one key.
pub(super) async fn adoption_refuses_unplaceable_rows(backend: Backend) {
    let (database, db) = backend.open().await;
    let refused = async |rows: &[(&str, &str, &str)], renames: &[NamespaceRename]| {
        refused_import(&db, rows, renames).await
    };

    let error = refused(
        &[
            ("aster_forge:cleanup", LEGACY_NAMESPACE, "cleanup"),
            ("other_b:x", "other_b", "x"),
            ("other_a:x", "other_a", "x"),
            ("other_a:y", "other_a", "y"),
        ],
        RENAMES,
    )
    .await;
    assert!(
        matches!(
            &error,
            ScheduledTaskImportError::UnmappedNamespaces { namespaces }
                if namespaces == &["other_a".to_owned(), "other_b".to_owned()]
        ),
        "{error:?}"
    );

    let error = refused(
        &[("aster_forge:Cleanup", LEGACY_NAMESPACE, "Cleanup")],
        RENAMES,
    )
    .await;
    assert!(
        matches!(
            &error,
            ScheduledTaskImportError::InvalidTaskName { task_id, error: ScheduledTaskNameError::InvalidStart }
                if task_id == "aster_forge:Cleanup"
        ),
        "{error:?}"
    );

    // Two legacy namespaces renamed onto one, each with a `cleanup`.
    let both = [
        NamespaceRename::new(LEGACY_NAMESPACE, NAMESPACE),
        NamespaceRename::new("aster_forge_old", NAMESPACE),
    ];
    let error = refused(
        &[
            ("aster_forge:cleanup", LEGACY_NAMESPACE, "cleanup"),
            ("aster_forge_old:cleanup", "aster_forge_old", "cleanup"),
            ("aster_forge_old:other", "aster_forge_old", "other"),
        ],
        &both,
    )
    .await;
    let ScheduledTaskImportError::Collisions { collisions } = &error else {
        panic!("expected collisions, got {error:?}");
    };
    assert_eq!(
        collisions,
        &[LegacyKeyCollision {
            task_id: KEY.id(),
            legacy_task_ids: vec![
                "aster_forge:cleanup".to_owned(),
                "aster_forge_old:cleanup".to_owned()
            ],
        }]
    );

    db.close().await.expect("close");
    database.cleanup().await;
}

/// Renames that are ambiguous or do not fit the legacy column are refused, and nothing changes.
pub(super) async fn adoption_refuses_bad_renames(backend: Backend) {
    let (database, db) = backend.open().await;
    let refused = async |rows: &[(&str, &str, &str)], renames: &[NamespaceRename]| {
        refused_import(&db, rows, renames).await
    };
    let rows = [("aster_forge:cleanup", LEGACY_NAMESPACE, "cleanup")];
    let ambiguous = [
        NamespaceRename::new(LEGACY_NAMESPACE, NAMESPACE),
        NamespaceRename::new(LEGACY_NAMESPACE, ReverseDns::new("com.astercosm.other")),
    ];
    assert!(matches!(
        refused(&rows, &ambiguous).await,
        ScheduledTaskImportError::AmbiguousRename {
            legacy: LEGACY_NAMESPACE
        }
    ));
    let chained = [
        NamespaceRename::new(LEGACY_NAMESPACE, NAMESPACE),
        NamespaceRename::new(
            "com.astercosm.forge.test",
            ReverseDns::new("com.astercosm.other"),
        ),
    ];
    assert!(matches!(
        refused(&rows, &chained).await,
        ScheduledTaskImportError::AmbiguousRename {
            legacy: "com.astercosm.forge.test"
        }
    ));
    // 65 bytes: valid reverse DNS, longer than the legacy namespace column.
    let too_long = [NamespaceRename::new(
        LEGACY_NAMESPACE,
        ReverseDns::new("com.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
    )];
    assert!(matches!(
        refused(&rows, &too_long).await,
        ScheduledTaskImportError::RenameTooLong {
            legacy: LEGACY_NAMESPACE
        }
    ));
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A rerun after an interruption between the rename and the copy: rows already under the target
/// namespace are taken as renamed, the rest are renamed, and everything is copied once.
pub(super) async fn adoption_resumes_after_the_rename(backend: Backend) {
    let (database, db) = backend.open().await;
    legacy_only(
        &db,
        &[
            (
                "com.astercosm.forge.test:cleanup",
                "com.astercosm.forge.test",
                "cleanup",
            ),
            (
                "aster_forge:audit-cleanup",
                LEGACY_NAMESPACE,
                "audit-cleanup",
            ),
        ],
    )
    .await;
    let outcome = legacy::import(RENAMES)
        .run(&SchemaManager::new(&db))
        .await
        .expect("import");
    assert_eq!(
        outcome,
        LegacyImportOutcome::Imported {
            inserted: 2,
            already_present: 0
        }
    );
    assert!(!has_table(&db, "scheduled_tasks").await);
    for id in [
        "com.astercosm.forge.test:cleanup",
        "com.astercosm.forge.test:audit-cleanup",
    ] {
        assert_eq!(
            column(&db, id, "namespace").await.as_deref(),
            Some("com.astercosm.forge.test"),
            "{id}"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}
