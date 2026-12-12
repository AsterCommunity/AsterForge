//! The MFA set, its tables and extending it together with the auth domain.

use super::*;

/// The MFA set creates both tables and the store connects from its `ForgeReady`.
pub(super) async fn the_mfa_set_makes_the_store_ready(backend: Backend) {
    let (database, db) = backend.open().await;
    // The MFA set alone, without the account flows' tables a product's startup adds.
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new()
            .extend(aster_forge_auth::accounts::migrations())
            .extend(aster_forge_auth::mfa::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
    )
    .await
    .expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(TableSpec::table)
            .collect::<Vec<_>>(),
        [
            ACCOUNTS_TABLE,
            aster_forge_auth::SESSIONS_TABLE,
            aster_forge_auth::PENDING_SIGN_INS_TABLE,
            "aster_forge_auth_username_holds",
            "aster_forge_auth_first_account",
            "aster_forge_auth_invitations",
            TOTP_TABLE,
            RECOVERY_TABLE
        ]
    );
    let store = MfaStore::connect(&ready, keys()).expect("store");
    assert_eq!(
        store.status(ALICE).await.expect("status"),
        MfaStatus {
            totp_enabled_at: None,
            totp_enrollment_staged: false,
            recovery_codes_remaining: 0
        }
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Without the MFA domain extended the store refuses to connect, naming exactly both tables and
/// the domain to extend; no MFA table exists.
pub(super) async fn without_the_mfa_domain_the_store_names_both_tables(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("no domain");
    let error = MfaStore::connect(&ready, keys()).expect_err("mfa not extended");
    assert_eq!(error.domain(), &MFA_DOMAIN);
    assert_eq!(
        error.unverified(),
        [
            SchemaGap::Table(TOTP_TABLE),
            SchemaGap::Table(RECOVERY_TABLE)
        ]
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.auth.mfa`'s migrations"),
        "{error}"
    );
    assert!(!has_table(&db, TOTP_TABLE).await);
    assert!(!has_table(&db, RECOVERY_TABLE).await);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A stand-in for the auth domain (`com.astercosm.forge.auth`, tokens and cooldowns), whose own
/// sets arrive later: one table, to prove the two domains coexist.
mod auth_domain {
    use super::*;

    pub(super) mod probe {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "aster_forge_auth_probe")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    pub(super) const ENTRY: &str = "com.astercosm.forge.auth/m20261203_000001_probe";

    fn create(_: DatabaseBackend) -> TableCreateStatement {
        Table::create()
            .table(Alias::new("aster_forge_auth_probe"))
            .if_not_exists()
            .col(
                ColumnDef::new(Alias::new("id"))
                    .big_integer()
                    .not_null()
                    .auto_increment()
                    .primary_key(),
            )
            .to_owned()
    }

    const PROBE: CreateForgeTable = CreateForgeTable::new(
        "m20261203_000001_probe",
        ForgeTableName::new("aster_forge_auth_probe"),
        create,
        &[],
    );

    pub(super) fn set() -> ForgeMigrationSet {
        ForgeMigrationSet::new(
            ReverseDns::new("com.astercosm.forge.auth"),
            vec![TableSpec::of::<probe::Entity>()],
        )
        .entry(PROBE)
    }
}

/// One product extends the accounts, auth and MFA domains: all run,
/// each is recorded under its own prefix, the store connects, and running again changes nothing.
/// Dropping the auth or MFA domain from the build later (the `mfa` feature toggled off, say) is
/// refused as unknown history naming exactly that domain's entries, before any change.
pub(super) async fn the_auth_and_mfa_domains_extend_together(backend: Backend) {
    let (database, db) = backend.open().await;
    let accounts = || ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations());
    let both = || {
        accounts()
            .extend(auth_domain::set())
            .extend(aster_forge_auth::mfa::migrations())
    };
    let ready = run_product_migrations::<NoProduct>(
        &db,
        both(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("both domains");
    MfaStore::connect(&ready, keys()).expect("mfa store");
    let rows = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT version FROM aster_forge_migrations ORDER BY version".to_owned(),
        ))
        .await
        .expect("history");
    let mut recorded: Vec<String> = rows
        .iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("version"))
        .collect();
    recorded.sort();
    assert_eq!(
        recorded,
        // Byte order: `.` sorts before `/`, so the accounts and MFA domains' entries come first.
        [
            "com.astercosm.forge.auth.accounts/m20261208_000001_accounts",
            "com.astercosm.forge.auth.accounts/m20261209_000001_sessions",
            "com.astercosm.forge.auth.accounts/m20261209_000002_pending_sign_ins",
            "com.astercosm.forge.auth.accounts/m20261209_000003_username_holds",
            "com.astercosm.forge.auth.accounts/m20261210_000002_first_account",
            "com.astercosm.forge.auth.accounts/m20261212_000001_invitations",
            "com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors",
            "com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes",
            auth_domain::ENTRY,
        ]
    );
    run_product_migrations::<NoProduct>(
        &db,
        both(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("again: nothing to do");

    let without_mfa = accounts().extend(auth_domain::set());
    let error = run_product_migrations::<NoProduct>(
        &db,
        without_mfa,
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("mfa dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        [
            "com.astercosm.forge.auth.mfa/m20261203_000001_totp_factors",
            "com.astercosm.forge.auth.mfa/m20261203_000002_recovery_codes",
        ]
    );

    let without_auth = accounts().extend(aster_forge_auth::mfa::migrations());
    let error = run_product_migrations::<NoProduct>(
        &db,
        without_auth,
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("auth dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(unknown.unknown, [auth_domain::ENTRY]);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Both tables reference the account table, `ON DELETE RESTRICT`: no factor or code without its
/// account, and an account that has them cannot be deleted from under them.
pub(super) async fn the_factor_tables_reference_accounts(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, TestClock::at(T0)).await;
    adopt_fixed(&db, &store, ALICE).await;
    let _codes = in_txn!(store, &db, ALICE, |auth| store
        .replace_recovery_codes_in(auth, RecoveryCodeCount::new::<1>()))
    .expect("codes");
    let unknown = 999;
    let at = "'2026-01-01 00:00:00'";
    for (table, sql) in [
        (
            TOTP_TABLE,
            format!("INSERT INTO {TOTP_TABLE} (account_id, updated_at) VALUES ({unknown}, {at})"),
        ),
        (
            RECOVERY_TABLE,
            format!(
                "INSERT INTO {RECOVERY_TABLE} (account_id, code_hash, used_at, created_at) \
                 VALUES ({unknown}, 'orphan', NULL, {at})"
            ),
        ),
    ] {
        assert!(
            db.execute_sql(&sql).await.is_err(),
            "{table}: no row without its account"
        );
    }
    assert!(
        db.execute_sql(&format!("DELETE FROM {ACCOUNTS_TABLE} WHERE id = {ALICE}"))
            .await
            .is_err(),
        "an account with factors is never deleted"
    );
    assert_eq!(count_rows(&db, TOTP_TABLE, ALICE).await, 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// MFA requires the accounts domain (its tables reference accounts): extended alone, it is refused
/// before any database access.
pub(super) async fn mfa_without_accounts_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let alone = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(aster_forge_auth::mfa::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("mfa without accounts");
    assert!(
        matches!(
            &alone,
            ForgeMigrationsError::Assembly(
                ForgeMigrationsAssemblyError::MissingRequiredDomain { domain, required }
            ) if *domain == MFA_DOMAIN && *required == ACCOUNTS_DOMAIN
        ),
        "{alone:?}"
    );
    assert!(
        !has_table(&db, "aster_forge_migrations").await,
        "refused before any change"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
