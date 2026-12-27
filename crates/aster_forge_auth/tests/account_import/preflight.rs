//! `AccountImport::check` in a product's upgrade preflight (#875): what it refuses stops the run
//! before any Forge entry, with the database as it was.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::import::AccountFix;
use aster_forge_db_migration::testing::{SchemaCapture, capture_schema};
use aster_forge_db_migration::{
    ForgeMigrationsError, ForgeMigrationsErrorKind, PendingProductMigrations, PreflightFuture,
    PreflightRefusal, ProductContext,
};
use sea_orm::DatabaseBackend;

use super::*;

pub(super) const IMPORT_ACCOUNTS: &str = "m20261217_000001_import_accounts";

pub(super) struct ImportAccounts;

impl MigrationName for ImportAccounts {
    fn name(&self) -> &'static str {
        IMPORT_ACCOUNTS
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for ImportAccounts {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        import(Shape::Drive).run(manager).await?;
        Ok(())
    }
}

/// The release that adopts the account table.
struct Product;

impl MigratorTrait for Product {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(ImportAccounts)]
    }
}

/// The product's preflight, as its documentation shows it.
fn refusals<'a>(
    db: PreflightConnection<'a>,
    pending: &'a PendingProductMigrations,
    _context: &'a ProductContext,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        let mut refusal = PreflightRefusal::new();
        if pending.contains(IMPORT_ACCOUNTS) {
            match import(Shape::Drive).check(&db).await? {
                AccountImportCheck::Refused(refused) => refusal.push(refused),
                AccountImportCheck::AlreadyMoved | AccountImportCheck::Importable(_) => {}
            }
        }
        refusal.finish()
    })
}

async fn upgrade(db: &DatabaseConnection) -> Result<(), ForgeMigrationsError> {
    run_product_migrations::<Product>(
        db,
        ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations()),
        &lock().with_preflight(refusals),
        clock(T0),
    )
    .await
    .map(|_| ())
}

/// Every column of the legacy users table.
const USER_COLUMNS: [&str; 14] = [
    "id",
    "policy_group_id",
    "nickname",
    "username",
    "email",
    "password_hash",
    "role",
    "status",
    "must_change_password",
    "session_version",
    "pending_email",
    "email_verified_at",
    "created_at",
    "updated_at",
];

/// Every table with its schema, and the legacy users, every column as text.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Contents {
    tables: Vec<String>,
    schemas: Vec<SchemaCapture>,
    users: Vec<Vec<Option<String>>>,
}

pub(super) async fn contents(db: &DatabaseConnection) -> Contents {
    let backend = db.get_database_backend();
    let sql = match backend {
        DatabaseBackend::Postgres => {
            "SELECT tablename::text FROM pg_tables WHERE schemaname = current_schema() ORDER BY 1"
        }
        DatabaseBackend::MySql => {
            "SELECT CAST(TABLE_NAME AS CHAR) FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() ORDER BY 1"
        }
        _ => "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY 1",
    };
    let tables: Vec<String> = db
        .query_all_raw(Statement::from_string(backend, sql))
        .await
        .expect("tables")
        .iter()
        .map(|row| row.try_get_by_index(0).expect("a table name"))
        .collect();
    let mut schemas = Vec::new();
    for table in &tables {
        schemas.push(capture_schema(db, table).await);
    }
    let text = match backend {
        DatabaseBackend::MySql => "CHAR",
        _ => "TEXT",
    };
    let columns = USER_COLUMNS.map(|column| format!("CAST({column} AS {text})"));
    let users = db
        .query_all_raw(Statement::from_string(
            backend,
            format!("SELECT {} FROM {USERS} ORDER BY id", columns.join(", ")),
        ))
        .await
        .expect("users")
        .iter()
        .map(|row| {
            (0..USER_COLUMNS.len())
                .map(|index| row.try_get_by_index(index).expect("a column as text"))
                .collect()
        })
        .collect();
    Contents {
        tables,
        schemas,
        users,
    }
}

/// A refused import stops the upgrade with the database as it was: no Forge table, no history, no
/// changed row. The product's command line gets the same refusals from the same check. Once the
/// row is fixed, the check answers `Importable` to both and the upgrade copies the accounts.
pub(super) async fn a_refused_import_stops_the_upgrade_unchanged(backend: Backend) {
    let (database, db) = backend.open().await;
    create_legacy_tables(&db, Shape::Drive).await;
    seed(
        &db,
        Shape::Drive,
        &[
            Legacy::new(1, "Carol"),
            Legacy::new(2, "carol").email("carol2@x.example"),
            Legacy::new(3, "dora").unverified(),
        ],
    )
    .await;
    let before = contents(&db).await;

    let error = upgrade(&db).await.expect_err("the preflight refuses");
    assert_eq!(contents(&db).await, before, "nothing changed");
    assert_eq!(
        error.kind(),
        ForgeMigrationsErrorKind::RefusedData,
        "the check's refusal, not a failure of the migration: {error:?}"
    );
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(
            text.contains("1 legacy account values cannot be imported"),
            "{text}"
        );
        assert!(!text.to_lowercase().contains("carol"), "{text}");
    }
    let detail = error.operator_detail().to_string();
    assert!(
        detail.ends_with(
            "\n  account 2: username \"carol\" is also account 1's; rename it, e.g. to \"carol-2\""
        ),
        "{detail}"
    );
    assert!(!detail.contains("@x.example"), "no address: {detail}");

    let import = import(Shape::Drive);
    let AccountImportCheck::Refused(refused) = check(&import, &db).await.expect("check") else {
        panic!("the command line's check refuses too");
    };
    let report = refused.import_report();
    assert_eq!((report.accounts, report.refused.len()), (3, 1));
    assert_eq!(report.unverified.len(), 1, "the whole report");

    import
        .fix(
            &SchemaManager::new(&db),
            &clock(T0),
            AccountId::new(2),
            AccountFix::Username("carol-2".to_owned()),
        )
        .await
        .expect("the fix applies");
    let checked = check(&import, &db).await.expect("check");
    assert!(
        matches!(&checked, AccountImportCheck::Importable(report) if report.unverified.len() == 1),
        "{checked:?}"
    );
    upgrade(&db).await.expect("the fixed upgrade");
    assert_eq!(account_rows(&db).await, 3, "every account copied");
    close(database, db).await;
}

/// A database without the legacy table (a new installation) has nothing to import: the pending
/// import passes the preflight and does nothing.
pub(super) async fn a_moved_table_passes_the_preflight(backend: Backend) {
    let (database, db) = backend.open().await;
    assert_eq!(
        check(&import(Shape::Drive), &db).await.expect("check"),
        AccountImportCheck::AlreadyMoved
    );
    upgrade(&db).await.expect("nothing to refuse");
    assert_eq!(account_rows(&db).await, 0);
    close(database, db).await;
}

/// An import configured for a table the database does not have is the product's misconfiguration,
/// with the import's own error, not a refusal of the data.
pub(super) async fn an_import_that_does_not_fit_is_a_misconfiguration(backend: Backend) {
    let (database, db) = backend.open().await;
    create_legacy_tables(&db, Shape::Drive).await;
    execute(&db, "DROP TABLE passkeys").await;
    let before = contents(&db).await;
    let error = upgrade(&db).await.expect_err("the import does not fit");
    assert_eq!(
        error.kind(),
        ForgeMigrationsErrorKind::Misconfigured,
        "a misfit, not a failed statement: {error:?}"
    );
    let ForgeMigrationsError::PreflightUnfit(unfit) = &error else {
        panic!("expected the import's misfit, got {error:?}");
    };
    assert!(
        matches!(
            unfit.downcast_ref::<AccountImportError>(),
            Some(AccountImportError::TableMissing { table: "passkeys" })
        ),
        "{unfit:?}"
    );
    assert_eq!(contents(&db).await, before, "nothing changed");
    close(database, db).await;
}
