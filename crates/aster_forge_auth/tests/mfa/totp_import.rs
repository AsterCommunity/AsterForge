//! The product's TOTP import: every record judged before anything is written, a rerun that does
//! nothing, no secret in any error, and the import from `AsterDrive`'s own legacy tables, decrypted
//! with a stand-in for its key.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "test fixture tables: raw column types on purpose (#713)"
)]

use aster_forge_auth::accounts::import::AccountImport;
use aster_forge_auth::mfa::{TotpImportCheck, TotpRefusal};
use aster_forge_db_migration::PreflightConnection;
use aster_forge_validation::identity::username::UsernamePolicy;
use sea_orm::ActiveValue::Set;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, PaginatorTrait as _,
    QueryFilter as _, QueryOrder as _, QuerySelect as _,
};

use super::*;

/// What the check of `records` answers, the product's legacy users already moved.
async fn check(
    db: &DatabaseConnection,
    store: &Stores,
    records: &[ImportedTotp],
) -> TotpImportCheck {
    let manager = SchemaManager::new(db);
    let users = AccountImport::new("users", UsernamePolicy::ASCII_4_TO_16);
    store
        .import
        .check(&PreflightConnection::new(&manager), &users, records)
        .await
        .expect("check")
}

/// Every record is judged first (a deleted account is no live account): one refused record writes
/// nothing, the report lists each refused
/// account with its problem in the records' order, and `check` reports the same without writing.
/// Once the records are right the import writes them all; run again it does nothing.
pub(super) async fn the_import_judges_every_record_before_writing(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, TestClock::at(T0)).await;
    let carol = AccountId::new(9);
    adopt_fixed(&db, &store, carol).await;
    let enabled = chrono::DateTime::from_timestamp(T0, 0).expect("time");
    let unknown = AccountId::new(999);
    let deleted = AccountId::new(10);
    execute(
        &db,
        &format!("UPDATE {ACCOUNTS_TABLE} SET deleted_at = created_at WHERE id = {deleted}"),
    )
    .await;
    let records = || {
        vec![
            imported(ALICE, FIXED, enabled, None),
            imported(BOB, FIXED, enabled, None),
            imported(ALICE, FIXED, enabled, None),
            imported(unknown, FIXED, enabled, None),
            imported(deleted, FIXED, enabled, None),
            imported(carol, FIXED, enabled, None),
        ]
    };
    let expected = vec![
        TotpRefusal {
            account: ALICE,
            problem: TotpImportProblem::Duplicate,
        },
        TotpRefusal {
            account: unknown,
            problem: TotpImportProblem::UnknownAccount,
        },
        TotpRefusal {
            account: deleted,
            problem: TotpImportProblem::UnknownAccount,
        },
        TotpRefusal {
            account: carol,
            problem: TotpImportProblem::FactorExists,
        },
    ];
    let TotpImportCheck::Refused(refusals) = check(&db, &store, &records()).await else {
        panic!("the check refuses");
    };
    assert_eq!(refusals.import_report().refused, expected, "check reports");
    let error = import(&db, &store, records()).await.expect_err("refused");
    let TotpImportError::Refused(report) = &error else {
        panic!("refused: {error:?}");
    };
    assert_eq!(report.refused, expected, "run refuses the same");
    for account in [ALICE, BOB] {
        assert_eq!(
            count_rows(&db, TOTP_TABLE, account).await,
            0,
            "nothing written for the good records either"
        );
    }

    let right = || {
        vec![
            imported(ALICE, FIXED, enabled, None),
            imported(BOB, FIXED, enabled, None),
        ]
    };
    assert_eq!(
        import(&db, &store, right()).await.expect("import"),
        TotpImportOutcome::Imported { factors: 2 }
    );
    assert_eq!(
        import(&db, &store, right()).await.expect("rerun"),
        TotpImportOutcome::AlreadyImported,
        "a rerun before the migration was recorded does nothing"
    );
    assert_eq!(
        check(&db, &store, &right()).await,
        TotpImportCheck::AlreadyImported
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// No secret reaches a `Debug`, an error or the migration's error text: only the account and the
/// problem.
pub(super) async fn no_secret_leaves_the_import(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, TestClock::at(T0)).await;
    let secret: Vec<u8> = b"0123456789abcdef-secret".to_vec();
    let marker = "0123456789abcdef";
    let record = imported(
        AccountId::new(999),
        &secret,
        chrono::DateTime::from_timestamp(T0, 0).expect("time"),
        None,
    );
    let shown = format!("{record:?} {:?}", TotpImportSecret::new(secret.clone()));
    assert!(!shown.contains(marker), "Debug shows no secret: {shown}");
    let error = import(&db, &store, vec![record])
        .await
        .expect_err("refused");
    let shown = format!("{error} {error:?}");
    let text = format!("{shown} {}", DbErr::from(error));
    assert!(
        text.contains("account 999") && text.contains("no live account"),
        "the account and the problem: {text}"
    );
    assert!(!text.contains(marker), "no secret: {text}");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// `AsterDrive`'s legacy tables as its migrations created them.
mod drive {
    /// `mfa_factors`.
    pub(super) mod mfa_factor {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "mfa_factors")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            pub user_id: i64,
            pub method: String,
            pub name: String,
            #[sea_orm(column_type = "Text")]
            pub secret_ciphertext: String,
            pub secret_version: i32,
            pub enabled_at: DateTimeUtc,
            pub last_used_at: Option<DateTimeUtc>,
            pub created_at: DateTimeUtc,
            pub updated_at: DateTimeUtc,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    /// `mfa_totp_used_steps`.
    pub(super) mod used_step {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "mfa_totp_used_steps")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            pub factor_id: i64,
            pub time_step: i64,
            pub used_at: DateTimeUtc,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }
}

/// A stand-in for `AsterDrive`'s secret key.
const DRIVE_KEY: &[u8] = b"a stand-in for AsterDrive's secret key, 32+";
/// `AsterDrive`'s sealing context for MFA secrets.
const DRIVE_CONTEXT: &[u8] = b"asterdrive:mfa-secret:v1";

/// `AsterDrive`'s AAD of a factor's secret.
fn drive_aad(user_id: i64) -> String {
    format!("mfa_factor:{user_id}:totp")
}

/// Creates `AsterDrive`'s two legacy tables.
async fn create_drive_tables(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    let time = |name: &str| {
        ColumnDef::new(Alias::new(name))
            .timestamp_with_time_zone()
            .to_owned()
    };
    manager
        .create_table(
            Table::create()
                .table(Alias::new("mfa_factors"))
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
                .col(
                    ColumnDef::new(Alias::new("method"))
                        .string_len(32)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("name"))
                        .string_len(255)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("secret_ciphertext"))
                        .text()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("secret_version"))
                        .integer()
                        .not_null(),
                )
                .col(time("enabled_at").not_null())
                .col(time("last_used_at").null())
                .col(time("created_at").not_null())
                .col(time("updated_at").not_null())
                .to_owned(),
        )
        .await
        .expect("mfa_factors");
    manager
        .create_table(
            Table::create()
                .table(Alias::new("mfa_totp_used_steps"))
                .col(
                    ColumnDef::new(Alias::new("id"))
                        .big_integer()
                        .not_null()
                        .auto_increment()
                        .primary_key(),
                )
                .col(
                    ColumnDef::new(Alias::new("factor_id"))
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("time_step"))
                        .big_integer()
                        .not_null(),
                )
                .col(time("used_at").not_null())
                .to_owned(),
        )
        .await
        .expect("mfa_totp_used_steps");
}

/// `AsterDrive`'s import step: its active TOTP factors, decrypted with its key, each with the
/// latest step it accepted, handed to the import.
async fn drive_totp_factors(db: &DatabaseConnection) -> Vec<ImportedTotp> {
    let factors = drive::mfa_factor::Entity::find()
        .filter(drive::mfa_factor::Column::Method.eq("totp"))
        .order_by_asc(drive::mfa_factor::Column::Id)
        .all(db)
        .await
        .expect("factors");
    let mut records = Vec::new();
    for factor in factors {
        let secret = aster_forge_crypto::decrypt_secret(
            DRIVE_KEY,
            DRIVE_CONTEXT,
            drive_aad(factor.user_id).as_bytes(),
            &factor.secret_ciphertext,
        )
        .expect("Drive's key opens its own rows");
        let latest: Option<i64> = drive::used_step::Entity::find()
            .select_only()
            .column_as(drive::used_step::Column::TimeStep.max(), "latest")
            .filter(drive::used_step::Column::FactorId.eq(factor.id))
            .into_tuple()
            .one(db)
            .await
            .expect("used steps")
            .flatten();
        records.push(ImportedTotp::new(
            AccountId::new(factor.user_id),
            TotpImportSecret::new(secret),
            factor.enabled_at,
            latest.and_then(TotpStep::new),
        ));
    }
    records
}

/// `AsterDrive`'s rows as it writes them: alice's and bob's factors sealed with its key, and the
/// steps it accepted for alice, the latest `current`.
async fn seed_drive_factors(db: &DatabaseConnection, enabled: DateTime<Utc>, current: TotpStep) {
    for (user_id, secret) in [(ALICE.get(), FIXED.to_vec()), (BOB.get(), vec![9_u8; 20])] {
        let sealed = aster_forge_crypto::encrypt_secret(
            DRIVE_KEY,
            DRIVE_CONTEXT,
            drive_aad(user_id).as_bytes(),
            &secret,
        )
        .expect("seal as Drive does");
        let factor = drive::mfa_factor::ActiveModel {
            user_id: Set(user_id),
            method: Set("totp".to_owned()),
            name: Set("phone".to_owned()),
            secret_ciphertext: Set(sealed),
            secret_version: Set(1),
            enabled_at: Set(enabled),
            last_used_at: Set(None),
            created_at: Set(enabled),
            updated_at: Set(enabled),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("a Drive factor");
        if user_id == ALICE.get() {
            for step in [current.get() - 5, current.get()] {
                drive::used_step::ActiveModel {
                    factor_id: Set(factor.id),
                    time_step: Set(step),
                    used_at: Set(enabled),
                    ..Default::default()
                }
                .insert(db)
                .await
                .expect("a used step");
            }
        }
    }
}

/// The import from `AsterDrive`'s own tables: its sealed secrets, decrypted with its key, become
/// Forge factors that verify, its used steps become the replay mark, and its tables are left as
/// they were for its own later migration to drop.
pub(super) async fn drive_factors_are_imported_from_its_tables(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0 + 7);
    let store = ready_store(&db, clock.clone()).await;
    create_drive_tables(&db).await;
    let enabled = chrono::DateTime::from_timestamp(T0 - 86_400, 0).expect("time");
    let current = TotpStep::containing(clock.now()).expect("after 1970");
    seed_drive_factors(&db, enabled, current).await;

    let records = drive_totp_factors(&db).await;
    assert_eq!(
        import(&db, &store, records).await.expect("import"),
        TotpImportOutcome::Imported { factors: 2 }
    );
    let budget = ample().await;
    assert_eq!(
        verify(
            &db,
            &store,
            ALICE,
            &budget,
            &raw_code_at(FIXED, clock.now())
        )
        .await,
        SecondFactorOutcome::Rejected,
        "the step Drive accepted last is spent"
    );
    assert_eq!(
        verify(
            &db,
            &store,
            ALICE,
            &budget,
            &raw_code_at(FIXED, clock.now() + STEP)
        )
        .await,
        SecondFactorOutcome::Accepted
    );
    assert_eq!(
        verify(
            &db,
            &store,
            BOB,
            &budget,
            &raw_code_at(&[9_u8; 20], clock.now())
        )
        .await,
        SecondFactorOutcome::Accepted,
        "no used step: an empty mark"
    );
    assert_eq!(
        (
            drive::mfa_factor::Entity::find()
                .count(&db)
                .await
                .expect("count"),
            drive::used_step::Entity::find()
                .count(&db)
                .await
                .expect("count"),
        ),
        (2, 2),
        "Drive's tables are left for its own migration"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
