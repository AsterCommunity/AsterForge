//! Adopting the legacy audit table.

#![expect(
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A shipped product migration creating the legacy table with the frozen builders.
struct LegacyAuditLogs;

impl MigrationName for LegacyAuditLogs {
    fn name(&self) -> &'static str {
        "m20260101_000001_audit_logs"
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for LegacyAuditLogs {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(legacy::create_audit_logs_table(
                manager.get_database_backend(),
            ))
            .await?;
        for index in legacy::create_audit_logs_base_indexes() {
            manager.create_index(index).await?;
        }
        Ok(())
    }
}

/// The adoption migration.
struct ImportAuditLogs;

impl MigrationName for ImportAuditLogs {
    fn name(&self) -> &'static str {
        "m20261204_000001_import_audit_logs"
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for ImportAuditLogs {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::import().run(manager).await?;
        Ok(())
    }
}

struct PreAdoption;

impl MigratorTrait for PreAdoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyAuditLogs)]
    }
}

struct Adopted;

impl MigratorTrait for Adopted {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(LegacyAuditLogs), Box::new(ImportAuditLogs)]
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

const LEGACY_COLUMNS: [&str; 10] = [
    "id",
    "user_id",
    "action",
    "entity_type",
    "entity_id",
    "entity_name",
    "details",
    "ip_address",
    "user_agent",
    "created_at",
];

/// Seeds the legacy table with explicit ids; `MySQL` keeps a stored `0` only with
/// `NO_AUTO_VALUE_ON_ZERO`, set by a statement-scoped hint.
async fn seed_legacy(db: &DatabaseConnection, ids: &[i64]) {
    let backend = db.get_database_backend();
    for &id in ids {
        let mut insert = Query::insert();
        insert
            .into_table(Alias::new("audit_logs"))
            .columns(LEGACY_COLUMNS.map(Alias::new));
        insert.values_panic([
            id.into(),
            Ord::max(id, 0).into(),
            format!("legacy.{id}").into(),
            "test".into(),
            Some(id).into(),
            Some(format!("name {id}")).into(),
            Option::<String>::None.into(),
            Some("127.0.0.1".to_owned()).into(),
            Option::<String>::None.into(),
            at(id, 123).into(),
        ]);
        let mut statement = backend.build(&insert);
        if backend == DatabaseBackend::MySql {
            let mode: String = db
                .query_one_raw(Statement::from_string(backend, "SELECT @@SESSION.sql_mode"))
                .await
                .expect("sql_mode")
                .and_then(|row| row.try_get_by_index::<String>(0).ok())
                .unwrap_or_default();
            let mode = if mode.is_empty() {
                "NO_AUTO_VALUE_ON_ZERO".to_owned()
            } else {
                format!("{mode},NO_AUTO_VALUE_ON_ZERO")
            };
            statement.sql = statement.sql.replacen(
                "INSERT ",
                &format!("INSERT /*+ SET_VAR(sql_mode = '{mode}') */ "),
                1,
            );
        }
        db.execute_raw(statement).await.expect("seed legacy row");
    }
}

/// Every row of `table` as text, ordered by id, for exact comparisons.
async fn rows(db: &DatabaseConnection, table: &str) -> Vec<Vec<Option<String>>> {
    let backend = db.get_database_backend();
    let (quote, text) = match backend {
        DatabaseBackend::MySql => ('`', "CHAR"),
        _ => ('"', "TEXT"),
    };
    let select = LEGACY_COLUMNS
        .iter()
        .map(|column| format!("CAST({quote}{column}{quote} AS {text})"))
        .collect::<Vec<_>>()
        .join(", ");
    db.query_all_raw(Statement::from_string(
        backend,
        format!("SELECT {select} FROM {table} ORDER BY {quote}id{quote}"),
    ))
    .await
    .expect("rows")
    .iter()
    .map(|row| {
        (0..LEGACY_COLUMNS.len())
            .map(|index| row.try_get_by_index::<Option<String>>(index).expect("text"))
            .collect()
    })
    .collect()
}

async fn ids(db: &DatabaseConnection, table: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = rows(db, table)
        .await
        .into_iter()
        .map(|row| {
            row[0]
                .as_deref()
                .and_then(|id| id.parse().ok())
                .expect("id")
        })
        .collect();
    ids.sort_unstable();
    ids
}

/// A fresh install: the legacy migration creates an empty table, the import drops it.
pub(super) async fn adoption_on_a_fresh_install(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = adopt(&db).await.expect("fresh install");
    assert!(!has_table(&db, "audit_logs").await);
    let store = AuditLogStore::connect(&ready, aster_forge_db::DbHandles::single(db.clone()))
        .expect("store");
    assert_eq!(
        create(&store, &db, request("first"))
            .await
            .expect("write")
            .created()
            .id,
        1
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An upgrade moves every row unchanged with its id, drops the legacy table, and new rows get
/// ids past the imported ones; a rerun changes nothing.
pub(super) async fn adoption_moves_rows_and_ids(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    seed_legacy(&db, &[3, 40]).await;
    let before = rows(&db, "audit_logs").await;
    let store = AuditLogStore::connect(
        &adopt(&db).await.expect("adopt"),
        aster_forge_db::DbHandles::single(db.clone()),
    )
    .expect("store");
    assert_eq!(rows(&db, TABLE).await, before, "every row moved unchanged");
    assert!(!has_table(&db, "audit_logs").await);
    imported_rows_keep_their_requests(&store, &db).await;
    let next = create(&store, &db, request("after.import"))
        .await
        .expect("new row")
        .created()
        .id;
    assert!(next > 40, "{next}");
    let after = rows(&db, TABLE).await;
    adopt(&db).await.expect("rerun");
    assert_eq!(rows(&db, TABLE).await, after, "a rerun changes nothing");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Imported rows carry the key `legacy:<id>` and the digest of the row's content as imported:
/// the same request under that key finds the row, whatever the store's clock reads, and any other
/// request conflicts.
async fn imported_rows_keep_their_requests(store: &AuditLogStore, db: &DatabaseConnection) {
    let imported = stored_entries(store).await;
    assert_eq!(
        imported
            .iter()
            .map(|entry| (entry.id, entry.idempotency_key.clone()))
            .collect::<Vec<_>>(),
        [(3, key("legacy:3")), (40, key("legacy:40"))]
    );
    // The request `seed_legacy` wrote as row 3.
    let legacy_request = AuditLogCreate {
        idempotency_key: key("legacy:3"),
        user_id: 3,
        action: "legacy.3".to_owned(),
        entity_type: "test".to_owned(),
        entity_id: Some(3),
        entity_name: Some("name 3".to_owned()),
        details: None,
        ip_address: Some("127.0.0.1".to_owned()),
        user_agent: None,
    };
    assert_eq!(
        create(store, db, legacy_request.clone())
            .await
            .expect("the imported request"),
        AuditLogCreateOutcome::AlreadyPresent(imported[0].clone())
    );
    assert!(matches!(
        create(
            store,
            db,
            AuditLogCreate {
                entity_name: Some("someone else".to_owned()),
                ..legacy_request
            }
        )
        .await,
        Err(AuditLogStoreError::IdempotencyConflict)
    ));
    assert_eq!(stored_entries(store).await, imported, "nothing written");
}

/// A legacy row whose derived key `legacy:<id>` is already taken by a row the store created is
/// refused before anything is written: the legacy table stays as it was (no column added), the
/// Forge row is unchanged.
pub(super) async fn adoption_refuses_a_taken_legacy_key(backend: Backend) {
    let (database, db) = backend.open().await;
    // The legacy schema and the Forge table, before the adoption migration runs.
    let store = AuditLogStore::connect(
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
        aster_forge_db::DbHandles::single(db.clone()),
    )
    .expect("store");
    let taken = create(
        &store,
        &db,
        AuditLogCreate {
            idempotency_key: key("legacy:7"),
            ..request("product")
        },
    )
    .await
    .expect("a product row under the legacy key")
    .created();
    seed_legacy(&db, &[7]).await;
    let before = rows(&db, "audit_logs").await;
    // The import a product's adoption migration runs, called directly to see its typed error.
    let manager = SchemaManager::new(&db);
    let error = legacy::import()
        .run(&manager)
        .await
        .expect_err("the taken key is refused");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. }
                if key == &vec!["idempotency_key".to_owned()]
        ),
        "{error:?}"
    );
    assert!(has_table(&db, "audit_logs").await, "the legacy table stays");
    assert_eq!(rows(&db, "audit_logs").await, before, "its rows unchanged");
    for column in ["idempotency_key", "request_digest"] {
        assert!(
            !manager
                .has_column("audit_logs", column)
                .await
                .expect("column check"),
            "the legacy table is never altered: {column}"
        );
    }
    assert_eq!(stored_entries(&store).await, [taken]);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Imported ids that leave no positive maximum (only ids below 1) still let new rows insert:
/// the `PostgreSQL` sequence restarts at 1.
pub(super) async fn ids_below_one_restart_the_sequence(backend: Backend) {
    for seeded in [&[-1_i64][..], &[-5, 0][..]] {
        let (database, db) = backend.open().await;
        #[expect(
            clippy::disallowed_methods,
            reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
        )]
        PreAdoption::up(&db, None).await.expect("legacy schema");
        seed_legacy(&db, seeded).await;
        assert_eq!(ids(&db, "audit_logs").await, seeded, "{seeded:?} seeded");
        let store = AuditLogStore::connect(
            &adopt(&db).await.expect("adopt"),
            aster_forge_db::DbHandles::single(db.clone()),
        )
        .expect("store");
        assert_eq!(
            ids(&db, TABLE).await,
            seeded,
            "{seeded:?} imported unchanged"
        );
        let next = create(&store, &db, request("after.import"))
            .await
            .expect("new row")
            .created()
            .id;
        assert!(next >= 1, "{seeded:?}: next id {next}");
        if db.get_database_backend() == DatabaseBackend::Postgres {
            assert_eq!(next, 1, "{seeded:?}");
        }
        db.close().await.expect("close");
        database.cleanup().await;
    }
}

/// A legacy table with a column the import would drop is refused before anything changes (on
/// `PostgreSQL` also a column differing from an expected one only in case); fixing it and
/// rerunning adopts.
pub(super) async fn an_unexpected_legacy_column_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    seed_legacy(&db, &[3, 40]).await;
    let mut extra = vec!["extra_note"];
    if backend_is_postgres(&db) {
        // `PostgreSQL` keeps quoted names case-sensitive: `"ACTION"` is another column.
        extra.push("\"ACTION\"");
    }
    for column in extra {
        db.execute_sql(&format!(
            "ALTER TABLE audit_logs ADD COLUMN {column} VARCHAR(16)"
        ))
        .await
        .expect("extra column");
        let before = rows(&db, "audit_logs").await;
        let error = adopt(&db).await.expect_err("unexpected column");
        // The import's refusal reaches the operator through `operator_detail` only.
        assert!(
            matches!(&error, ForgeMigrationsError::ProductMigrations(_))
                && error
                    .operator_detail()
                    .to_string()
                    .contains(column.trim_matches('"')),
            "{}",
            error.operator_detail()
        );
        assert_eq!(rows(&db, "audit_logs").await, before, "the source is kept");
        assert!(
            !has_table(&db, TABLE).await || count_rows(&db, TABLE).await == 0,
            "nothing imported"
        );
        db.execute_sql(&format!("ALTER TABLE audit_logs DROP COLUMN {column}"))
            .await
            .expect("drop extra column");
    }
    adopt(&db).await.expect("adopt after the fix");
    assert_eq!(count_rows(&db, TABLE).await, 2);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An import interrupted after its copy resumes by only dropping; an already imported row that
/// differs is a conflict; naming the Forge table as the source is refused.
pub(super) async fn an_interrupted_import_resumes(backend: Backend) {
    let (database, db) = backend.open().await;
    #[expect(
        clippy::disallowed_methods,
        reason = "seeds the pre-adoption product schema, which predates the Forge migrations"
    )]
    PreAdoption::up(&db, None).await.expect("legacy schema");
    seed_legacy(&db, &[3, 40]).await;
    run_product_migrations::<PreAdoption>(
        &db,
        ForgeMigrations::new().extend(migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("forge table");
    let manager = SchemaManager::new(&db);
    // What the interrupted copy wrote: the legacy row with its derived key (the digest, never
    // compared for an imported row, is a placeholder here).
    let columns = LEGACY_COLUMNS.join(", ");
    db.execute_sql(&format!(
        "INSERT INTO {TABLE} ({columns}, idempotency_key, request_digest) \
         SELECT {columns}, 'legacy:3', {digest} FROM audit_logs WHERE id = 3",
        digest = placeholder_digest(db.get_database_backend()),
    ))
    .await
    .expect("half copied");
    db.execute_sql(&format!(
        "UPDATE {TABLE} SET action = 'changed' WHERE id = 3"
    ))
    .await
    .expect("diverge");
    let error = legacy::import()
        .run(&manager)
        .await
        .expect_err("diverged row");
    assert!(
        matches!(
            &error,
            LegacyImportError::Conflicts { key, rows: 1, .. } if key == &vec!["id".to_owned()]
        ),
        "{error}"
    );
    db.execute_sql(&format!(
        "UPDATE {TABLE} SET action = 'legacy.3' WHERE id = 3"
    ))
    .await
    .expect("restore");
    for result in [
        legacy::import().from_table(TABLE).run(&manager).await,
        legacy::import().from_table(TABLE).discard(&manager).await,
    ] {
        assert!(matches!(result, Err(LegacyImportError::ForgeTable { .. })));
    }
    assert!(has_table(&db, TABLE).await);
    assert_eq!(
        legacy::import().run(&manager).await.expect("resume"),
        LegacyImportOutcome::Imported {
            inserted: 1,
            already_present: 1
        }
    );
    assert_eq!(
        legacy::import().run(&manager).await.expect("again"),
        LegacyImportOutcome::NoLegacyTable
    );
    let renamed = legacy::import().from_table("product_audit");
    assert_eq!(renamed.source(), "product_audit");
    assert_eq!(renamed.target(), TABLE);
    db.close().await.expect("close");
    database.cleanup().await;
}
