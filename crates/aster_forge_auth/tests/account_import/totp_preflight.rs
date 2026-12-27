//! `TotpImport::check` in a product's upgrade preflight (#880), before the database has any Forge
//! table: the accounts are still the legacy users, and a refusal stops the run unchanged. The
//! product has `AsterDrive`'s shape: one migration imports the accounts, the next its TOTP
//! factors, decrypted with a key that reaches both the preflight and the migration through the
//! run's [`ProductContext`].

use aster_forge_auth::mfa::{
    ImportedTotp, MfaSecretKeys, TotpImport, TotpImportCheck, TotpImportError, TotpImportProblem,
    TotpImportSecret, TotpRefusal, TotpRefusals,
};
use aster_forge_crypto::MasterKey;
use aster_forge_db_migration::{
    ForgeMigrationsError, ForgeMigrationsErrorKind, PendingProductMigrations, PreflightError,
    PreflightFuture, PreflightRefusal, ProductContext, ProductPreflight,
};

use super::preflight::{Contents, IMPORT_ACCOUNTS, ImportAccounts, contents};
use super::*;

const IMPORT_TOTP: &str = "m20261217_000002_import_totp";
/// The product's table of TOTP factors.
const FACTORS: &str = "mfa_factors";
/// Its column with the sealed content.
const SEALED: &str = "secret_ciphertext";
/// Forge's table of TOTP factors.
const FORGE_FACTORS: &str = "aster_forge_auth_totp_factors";
/// The product's own key and sealing context.
const PRODUCT_KEY: &[u8] = b"the product's own key, at least 32 bytes";
const PRODUCT_CONTEXT: &[u8] = b"product:mfa:v1";
/// What a factor holds, decrypted.
const CONTENT: [u8; 20] = [7; 20];

/// What the TOTP import needs from the product's configuration, carried in the upgrade run's
/// [`ProductContext`].
#[derive(Clone)]
struct TotpKeys {
    product: &'static [u8],
    import: TotpImport,
}

/// The run has no [`TotpKeys`] in its product context.
#[derive(Debug, thiserror::Error)]
#[error("the upgrade run has no TOTP keys in its product context")]
struct KeysNotSet;

fn configured() -> TotpKeys {
    TotpKeys {
        product: PRODUCT_KEY,
        import: TotpImport::new(MfaSecretKeys::new(MasterKey::generate()), clock(T0)),
    }
}

/// The product's factors, decrypted: the one query its preflight, its migration and its command
/// line share.
async fn legacy_factors(
    db: &PreflightConnection<'_>,
    key: &[u8],
) -> Result<Vec<ImportedTotp>, DbErr> {
    let mut select = Query::select();
    select
        .columns(["user_id", SEALED, "enabled_at"].map(Alias::new))
        .from(Alias::new(FACTORS))
        .order_by(Alias::new("id"), Order::Asc);
    let mut records = Vec::new();
    for row in db.query_all(db.backend().build(&select)).await? {
        let user: i64 = row.try_get_by_index(0)?;
        let sealed: String = row.try_get_by_index(1)?;
        let content =
            aster_forge_crypto::decrypt_secret(key, PRODUCT_CONTEXT, &user.to_be_bytes(), &sealed)
                .expect("the product's key opens its rows");
        records.push(ImportedTotp::new(
            AccountId::new(user),
            TotpImportSecret::new(content),
            row.try_get_by_index(2)?,
            None,
        ));
    }
    Ok(records)
}

struct ImportTotp;

impl MigrationName for ImportTotp {
    fn name(&self) -> &'static str {
        IMPORT_TOTP
    }
}

#[sea_orm_migration::async_trait::async_trait]
impl MigrationTrait for ImportTotp {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let keys = ProductContext::current::<TotpKeys>()
            .ok_or_else(|| DbErr::Migration(KeysNotSet.to_string()))?;
        let records = legacy_factors(&PreflightConnection::new(manager), keys.product).await?;
        keys.import.run(manager, records).await?;
        Ok(())
    }
}

/// The release that adopts Forge's accounts and MFA.
struct Product;

impl MigratorTrait for Product {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(ImportAccounts), Box::new(ImportTotp)]
    }
}

/// The product's preflight: what either import refuses, in one refusal.
fn both_imports<'a>(
    db: PreflightConnection<'a>,
    pending: &'a PendingProductMigrations,
    context: &'a ProductContext,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        let mut refusal = PreflightRefusal::new();
        if pending.contains(IMPORT_ACCOUNTS) {
            match import(Shape::Drive).check(&db).await? {
                AccountImportCheck::Refused(refused) => refusal.push(refused),
                AccountImportCheck::AlreadyMoved | AccountImportCheck::Importable(_) => {}
            }
        }
        check_totp(&db, pending, context, &mut refusal).await?;
        refusal.finish()
    })
}

/// The TOTP half alone, for what it finds wrong with the legacy users itself.
fn totp_alone<'a>(
    db: PreflightConnection<'a>,
    pending: &'a PendingProductMigrations,
    context: &'a ProductContext,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        let mut refusal = PreflightRefusal::new();
        check_totp(&db, pending, context, &mut refusal).await?;
        refusal.finish()
    })
}

async fn check_totp(
    db: &PreflightConnection<'_>,
    pending: &PendingProductMigrations,
    context: &ProductContext,
    refusal: &mut PreflightRefusal,
) -> Result<(), PreflightError> {
    if pending.contains(IMPORT_TOTP) {
        let keys = context
            .get::<TotpKeys>()
            .ok_or_else(|| PreflightError::Unfit(Box::new(KeysNotSet)))?;
        let records = legacy_factors(db, keys.product).await?;
        match keys
            .import
            .check(db, &import(Shape::Drive), &records)
            .await?
        {
            TotpImportCheck::Refused(refused) => refusal.push(refused),
            TotpImportCheck::AlreadyImported | TotpImportCheck::Importable => {}
        }
    }
    Ok(())
}

/// The upgrade, with the product's keys in the run's context or without a context at all.
async fn upgrade_with(
    db: &DatabaseConnection,
    preflight: ProductPreflight,
    keys: Option<TotpKeys>,
) -> Result<(), ForgeMigrationsError> {
    let options = lock().with_preflight(preflight);
    let options = match keys {
        Some(keys) => options.with_product_context(ProductContext::new(keys)),
        None => options,
    };
    run_product_migrations::<Product>(
        db,
        ForgeMigrations::new()
            .extend(aster_forge_auth::accounts::migrations())
            .extend(aster_forge_auth::mfa::migrations()),
        &options,
        clock(T0),
    )
    .await
    .map(|_| ())
}

/// The upgrade without the product's context.
async fn upgrade_without_keys(
    db: &DatabaseConnection,
    preflight: ProductPreflight,
) -> Result<(), ForgeMigrationsError> {
    upgrade_with(db, preflight, None).await
}

async fn upgrade(
    db: &DatabaseConnection,
    preflight: ProductPreflight,
) -> Result<(), ForgeMigrationsError> {
    upgrade_with(db, preflight, Some(configured())).await
}

/// The check as the product's command line calls it, outside any upgrade.
async fn command_line(db: &DatabaseConnection) -> Result<TotpImportCheck, TotpImportError> {
    let manager = SchemaManager::new(db);
    let db = PreflightConnection::new(&manager);
    let keys = configured();
    let records = legacy_factors(&db, keys.product).await.expect("factors");
    keys.import
        .check(&db, &import(Shape::Drive), &records)
        .await
}

async fn refused(db: &DatabaseConnection) -> TotpRefusals {
    let TotpImportCheck::Refused(refused) = command_line(db).await.expect("check") else {
        panic!("the command line's check refuses too");
    };
    refused
}

/// The product before the upgrade: `users`, and one factor per pair of a user id and its content.
async fn seeded(
    backend: Backend,
    users: &[Legacy],
    factors: &[(i64, &[u8])],
) -> (TestDatabase, DatabaseConnection) {
    let (database, db) = backend.open().await;
    create_legacy_tables(&db, Shape::Drive).await;
    seed(&db, Shape::Drive, users).await;
    let mut enabled_at = ColumnDef::new(Alias::new("enabled_at"));
    if backend_is_mysql(&db) {
        enabled_at.custom(Alias::new("datetime(6)"));
    } else {
        enabled_at.timestamp_with_time_zone();
    }
    db.execute(
        Table::create()
            .table(Alias::new(FACTORS))
            .col(
                ColumnDef::new(Alias::new("id"))
                    .big_integer()
                    .not_null()
                    .auto_increment()
                    .primary_key(),
            )
            .col(
                ColumnDef::new(Alias::new("user_id"))
                    .big_integer()
                    .not_null(),
            )
            .col(ColumnDef::new(Alias::new(SEALED)).text().not_null())
            .col(enabled_at.not_null()),
    )
    .await
    .expect("the product's factors");
    for (user, content) in factors {
        let sealed = aster_forge_crypto::encrypt_secret(
            PRODUCT_KEY,
            PRODUCT_CONTEXT,
            &user.to_be_bytes(),
            content,
        )
        .expect("seal as the product does");
        let mut insert = Query::insert();
        insert
            .into_table(Alias::new(FACTORS))
            .columns(["user_id", SEALED, "enabled_at"].map(Alias::new))
            .values_panic([(*user).into(), sealed.into(), at(T0 - 86_400).into()]);
        db.execute(&insert).await.expect("a factor");
    }
    (database, db)
}

/// The whole database as a refused upgrade must leave it: every table's schema, the legacy users,
/// and the product's factors.
async fn everything(db: &DatabaseConnection) -> (Contents, Vec<(i64, i64, String, DateTime<Utc>)>) {
    let rows = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT id, user_id, {SEALED}, enabled_at FROM {FACTORS} ORDER BY id"),
        ))
        .await
        .expect("factors");
    let factors = rows
        .iter()
        .map(|row| {
            (
                row.try_get_by_index(0).expect("id"),
                row.try_get_by_index(1).expect("user"),
                row.try_get_by_index(2).expect("content"),
                row.try_get_by_index(3).expect("time"),
            )
        })
        .collect();
    (contents(db).await, factors)
}

async fn forge_factors(db: &DatabaseConnection) -> i64 {
    scalar::<i64>(db, &format!("SELECT COUNT(*) FROM {FORGE_FACTORS}"))
        .await
        .expect("count")
}

/// A factor of an account the product does not have stops the upgrade with the database as it
/// was, also the accounts, which would have been imported first. Without that factor the check
/// answers `Importable`, though no Forge table exists, and the same upgrade imports the rest.
pub(super) async fn a_refused_factor_stops_the_upgrade_unchanged(backend: Backend) {
    let (database, db) = seeded(
        backend,
        &[Legacy::new(1, "carol"), Legacy::new(2, "dora")],
        &[(1, &CONTENT), (2, &CONTENT), (999, &CONTENT)],
    )
    .await;
    let before = everything(&db).await;

    let error = upgrade(&db, both_imports)
        .await
        .expect_err("the preflight refuses");
    assert_eq!(everything(&db).await, before, "nothing changed");
    assert_eq!(
        error.kind(),
        ForgeMigrationsErrorKind::RefusedData,
        "the check's refusal, not a failure of the migration: {error:?}"
    );
    let detail = error.operator_detail().to_string();
    assert!(
        detail.contains("1 TOTP factor(s) refused\n  account 999: no live account has this id"),
        "{detail}"
    );

    assert_eq!(
        refused(&db).await.import_report().refused,
        [TotpRefusal {
            account: AccountId::new(999),
            problem: TotpImportProblem::UnknownAccount,
        }]
    );
    assert_eq!(everything(&db).await, before, "the command line only reads");

    execute(&db, &format!("DELETE FROM {FACTORS} WHERE user_id = 999")).await;
    assert_eq!(
        command_line(&db).await.expect("check"),
        TotpImportCheck::Importable
    );
    upgrade(&db, both_imports).await.expect("the fixed upgrade");
    assert_eq!((account_rows(&db).await, forge_factors(&db).await), (2, 2));
    close(database, db).await;
}

/// Accounts and factors refused in one upgrade are one refusal that lists both.
pub(super) async fn one_refusal_lists_accounts_and_factors(backend: Backend) {
    let (database, db) = seeded(
        backend,
        &[
            Legacy::new(1, "Carol"),
            Legacy::new(2, "carol").email("carol2@x.example"),
        ],
        &[(2, &CONTENT), (999, &CONTENT)],
    )
    .await;
    let before = everything(&db).await;
    let error = upgrade(&db, both_imports)
        .await
        .expect_err("the preflight refuses");
    let detail = error.operator_detail().to_string();
    for line in [
        "\n  account 2: username \"carol\" is also account 1's",
        "\n  account 999: no live account has this id",
    ] {
        assert!(detail.contains(line), "{line}: {detail}");
    }
    assert_eq!(
        refused(&db).await.import_report().refused.len(),
        1,
        "account 2's factor is fine: its row becomes an account once it is fixed"
    );
    assert_eq!(everything(&db).await, before, "nothing changed");
    close(database, db).await;
}

/// An import that ran without its migration being recorded passes the preflight, and the rerun
/// changes nothing.
pub(super) async fn an_imported_factor_passes_the_preflight(backend: Backend) {
    let (database, db) = seeded(backend, &[Legacy::new(1, "carol")], &[(1, &CONTENT)]).await;
    upgrade(&db, both_imports).await.expect("the upgrade");
    execute(
        &db,
        &format!("DELETE FROM seaql_migrations WHERE version = '{IMPORT_TOTP}'"),
    )
    .await;
    assert_eq!(
        command_line(&db).await.expect("check"),
        TotpImportCheck::AlreadyImported
    );
    upgrade(&db, both_imports).await.expect("the rerun");
    assert_eq!(forge_factors(&db).await, 1);
    close(database, db).await;
}

/// A database without legacy users and without Forge's tables has no account: a factor is refused,
/// and the missing tables are no error.
pub(super) async fn without_any_account_table_no_account_exists(backend: Backend) {
    let (database, db) = seeded(backend, &[], &[(1, &CONTENT)]).await;
    execute(&db, &format!("DROP TABLE {USERS}")).await;
    assert_eq!(
        refused(&db).await.import_report().refused,
        [TotpRefusal {
            account: AccountId::new(1),
            problem: TotpImportProblem::UnknownAccount,
        }]
    );
    execute(&db, &format!("DELETE FROM {FACTORS}")).await;
    assert_eq!(
        command_line(&db).await.expect("check"),
        TotpImportCheck::Importable
    );
    close(database, db).await;
}

/// Legacy users the account import cannot read are its own misfit, not a refusal of the factors.
pub(super) async fn legacy_users_that_do_not_fit_are_a_misconfiguration(backend: Backend) {
    let (database, db) = seeded(backend, &[Legacy::new(1, "carol")], &[(1, &CONTENT)]).await;
    execute(
        &db,
        &format!("ALTER TABLE {USERS} DROP COLUMN must_change_password"),
    )
    .await;
    let expected = |error: &AccountImportError| {
        matches!(
            error,
            AccountImportError::SourceShape { table: USERS, missing }
                if missing[..] == ["must_change_password"]
        )
    };

    let error = upgrade(&db, totp_alone)
        .await
        .expect_err("the users do not fit");
    let ForgeMigrationsError::PreflightUnfit(unfit) = &error else {
        panic!("expected the account import's misfit, got {error:?}");
    };
    assert!(
        unfit.downcast_ref().is_some_and(expected),
        "the account import's own error: {unfit:?}"
    );
    let error = command_line(&db)
        .await
        .expect_err("nor on the command line");
    assert!(
        matches!(&error, TotpImportError::LegacyUsers(users) if expected(users)),
        "{error:?}"
    );
    close(database, db).await;
}

/// A run started without the product's keys fails with the product's own error; it neither panics
/// nor changes the database.
pub(super) async fn a_run_without_the_keys_is_a_misconfiguration(backend: Backend) {
    let (database, db) = seeded(backend, &[Legacy::new(1, "carol")], &[(1, &CONTENT)]).await;
    let before = everything(&db).await;
    let error = upgrade_without_keys(&db, both_imports)
        .await
        .expect_err("no keys");
    let ForgeMigrationsError::PreflightUnfit(unfit) = &error else {
        panic!("expected the product's error, got {error:?}");
    };
    assert!(unfit.is::<KeysNotSet>(), "{unfit:?}");
    assert_eq!(everything(&db).await, before, "nothing changed");
    close(database, db).await;
}

/// No text of a refusal holds a factor's content, only its length.
pub(super) async fn a_refusal_never_holds_a_factor(backend: Backend) {
    const MARKER: &str = "kestrel-41";
    let (database, db) = seeded(
        backend,
        &[Legacy::new(1, "carol")],
        &[(1, MARKER.as_bytes())],
    )
    .await;
    let error = upgrade(&db, both_imports)
        .await
        .expect_err("the preflight refuses");
    let refused = refused(&db).await;
    let detail = error.operator_detail().to_string();
    assert!(
        detail.contains("account 1: ") && detail.contains("10 bytes"),
        "{detail}"
    );
    let bytes = format!("{:?}", MARKER.as_bytes());
    let bytes = bytes.trim_matches(['[', ']']);
    for text in [
        detail,
        error.to_string(),
        format!("{error:?}"),
        refused.to_string(),
        format!("{refused:?}"),
    ] {
        assert!(!text.contains(MARKER) && !text.contains(bytes), "{text}");
    }
    close(database, db).await;
}
