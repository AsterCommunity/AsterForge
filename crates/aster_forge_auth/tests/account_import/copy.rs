//! What the copy writes: every legacy row as its account, the standings of §1.3, the public ids,
//! the next id, and reruns.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::import::{AccountImportOutcome, CredentialCount};
use aster_forge_auth::accounts::{AccountStatus, EmailStanding, StandingKind};

use super::*;

/// The session version a legacy row carries into the import.
const LEGACY_VERSION: i64 = 7;

/// Every column follows the import's rules: canonical name and address, copied times, status,
/// session version and flag, pending address cleared; the standing and the hash follow the
/// confirmed address and the linked identities. The copy records that accounts existed.
pub(super) async fn every_row_becomes_its_account(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    let mut disabled = Legacy::new(2, "Bert");
    "disabled".clone_into(&mut disabled.status);
    disabled.must_change_password = true;
    disabled.session_version = LEGACY_VERSION;
    let mut without_password = Legacy::new(5, "emil");
    without_password.password_hash = String::new();
    seed(
        &db,
        Shape::Drive,
        &[
            Legacy::new(0, "zara"),
            Legacy::new(1, "Anna").email("Anna@X.Example"),
            disabled,
            Legacy::new(3, "carl").unverified(),
            Legacy::new(4, "dora").unverified(),
            without_password,
        ],
    )
    .await;
    credential(&db, "external_auth_identities", 3).await;
    assert!(
        !store(&db).await.any_ever_in(&db).await.expect("any"),
        "nothing imported yet: first-run setup is open"
    );

    let outcome = import(Shape::Drive)
        .run(&SchemaManager::new(&db))
        .await
        .expect("import");
    assert_eq!(
        outcome,
        AccountImportOutcome::Copied {
            accounts: 6,
            next_id: 6
        }
    );
    let store = store(&db).await;
    assert!(
        store.any_ever_in(&db).await.expect("any"),
        "the import records that accounts existed: first-run setup stays closed"
    );
    assert_eq!(
        account(&store, &db, 0).await.username(),
        "zara",
        "an id of 0 is kept, also on MySQL"
    );
    let anna = account(&store, &db, 1).await;
    assert_eq!(anna.username(), "anna", "stored canonical");
    assert_eq!(anna.email(), "anna@x.example", "stored canonical");
    assert_eq!(anna.standing(), EmailStanding::Assumed);
    assert!(anna.has_password());
    assert_eq!(anna.status(), AccountStatus::Active);
    assert_eq!(anna.created_at(), at(T0 + 3600));
    let bert = account(&store, &db, 2).await;
    assert_eq!(bert.status(), AccountStatus::Disabled);
    assert!(bert.must_change_password());
    assert_eq!(
        bert.session_version().value(),
        LEGACY_VERSION.unsigned_abs() + 1,
        "imported version = legacy version + 1, so every token bound to the old version is refused"
    );
    let carl = account(&store, &db, 3).await;
    assert_eq!(
        (carl.standing(), carl.has_password()),
        (EmailStanding::Unchecked, false),
        "unconfirmed with a linked identity: no password signs in to it today"
    );
    let dora = account(&store, &db, 4).await;
    assert_eq!(
        (dora.standing(), dora.has_password()),
        (EmailStanding::AwaitingActivation, true),
        "unconfirmed without one: the password stays, activation opens it"
    );
    assert_eq!(
        dora.registration_expires_at(),
        None,
        "an imported account is never removed for not activating (47, 2026-12-10)"
    );
    assert!(!account(&store, &db, 5).await.has_password(), "empty hash");
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM {TABLE} WHERE pending_email IS NOT NULL")
        )
        .await,
        Some(0),
        "pending changes are not carried over"
    );
    close(database, db).await;
}

/// The preflight lists every account without a confirmed address, with what it becomes and what
/// else it signs in with.
pub(super) async fn unconfirmed_accounts_are_listed(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    seed(
        &db,
        Shape::Drive,
        &[
            Legacy::new(1, "anna"),
            Legacy::new(2, "bert").unverified(),
            Legacy::new(3, "carl").unverified(),
        ],
    )
    .await;
    credential(&db, "external_auth_identities", 2).await;
    credential(&db, "external_auth_identities", 2).await;
    credential(&db, "passkeys", 2).await;
    credential(&db, "passkeys", 1).await;
    let AccountImportCheck::Importable(report) =
        check(&import(Shape::Drive), &db).await.expect("check")
    else {
        panic!("a legacy table the import takes");
    };
    assert!(report.is_importable());
    assert_eq!(report.accounts, 3);
    let listed: Vec<_> = report
        .unverified
        .iter()
        .map(|unverified| {
            (
                unverified.account.get(),
                unverified.username.as_str(),
                unverified.email.as_str(),
                unverified.standing,
                unverified.linked_identities,
                unverified.credentials.clone(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            (
                2,
                "bert",
                "bert@x.example",
                StandingKind::Unchecked,
                2,
                vec![CredentialCount {
                    label: "passkey",
                    count: 1
                }]
            ),
            (
                3,
                "carl",
                "carl@x.example",
                StandingKind::AwaitingActivation,
                0,
                vec![CredentialCount {
                    label: "passkey",
                    count: 0
                }]
            ),
        ]
    );
    assert!(
        !format!("{:?}", report.unverified).contains("x.example"),
        "Debug leaves addresses out"
    );
    assert_eq!(account_rows(&db).await, 0, "the check changes nothing");
    close(database, db).await;
}

/// A product that keeps public ids keeps them: the account's public id is the legacy UUID.
pub(super) async fn public_ids_come_from_the_legacy_column(backend: Backend) {
    let (database, db) = open(backend, Shape::Yggdrasil).await;
    seed(&db, Shape::Yggdrasil, &[Legacy::new(1, "anna")]).await;
    import(Shape::Yggdrasil)
        .run(&SchemaManager::new(&db))
        .await
        .expect("import");
    let anna = account(&store(&db).await, &db, 1).await;
    assert_eq!(
        anna.public_id().get().simple().to_string(),
        public_uuid(1),
        "the same UUID"
    );
    close(database, db).await;
}

/// New accounts continue after the highest id the legacy table ever handed out, also when its
/// highest rows were deleted: an old id never names a new account.
pub(super) async fn new_ids_continue_after_the_high_water_mark(backend: Backend) {
    let (database, pool) = open(backend, Shape::Drive).await;
    // One connection, so the session the import used is the one read afterwards.
    let db = independent_connections(&database, 1).await.remove(0);
    seed_counted(&db, &["anna", "bert", "carl"]).await;
    let mysql = backend_is_mysql(&db);
    if mysql {
        // `MySQL` caches table statistics: this reading would answer 4 to a cached read.
        scalar::<i64>(
            &db,
            &format!(
                "SELECT CAST(AUTO_INCREMENT AS SIGNED) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{USERS}'"
            ),
        )
        .await;
    }
    seed_counted(&db, &["dora", "emil"]).await;
    execute(&db, &format!("DELETE FROM {USERS} WHERE id > 3")).await;
    let expiry = || async {
        scalar::<i64>(
            &db,
            "SELECT CAST(@@SESSION.information_schema_stats_expiry AS SIGNED)",
        )
        .await
    };
    let before = if mysql { expiry().await } else { None };

    let outcome = import(Shape::Drive)
        .run(&SchemaManager::new(&db))
        .await
        .expect("import");
    if mysql {
        assert_eq!(expiry().await, before, "the session's setting is restored");
    }
    assert_eq!(
        outcome,
        AccountImportOutcome::Copied {
            accounts: 3,
            next_id: 6
        }
    );
    let store = store(&db).await;
    assert_eq!(
        register(&store, &db, "frida").await.id().get(),
        6,
        "the first registration after the import takes the next id, not a deleted user's"
    );
    db.close().await.expect("close");
    close(database, pool).await;
}

/// Until the legacy table is moved it is the truth: a second run copies it again, with what the
/// old version changed in between (a rename, a deletion, a new user).
pub(super) async fn a_rerun_copies_the_legacy_table_again(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    seed(
        &db,
        Shape::Drive,
        &[Legacy::new(1, "anna"), Legacy::new(2, "bert")],
    )
    .await;
    let manager = SchemaManager::new(&db);
    import(Shape::Drive).run(&manager).await.expect("import");
    execute(
        &db,
        &format!("UPDATE {USERS} SET username = 'annie' WHERE id = 1"),
    )
    .await;
    execute(&db, &format!("DELETE FROM {USERS} WHERE id = 2")).await;
    seed(&db, Shape::Drive, &[Legacy::new(3, "carl")]).await;

    let outcome = import(Shape::Drive).run(&manager).await.expect("again");
    assert_eq!(
        outcome,
        AccountImportOutcome::Copied {
            accounts: 2,
            next_id: 4
        }
    );
    let store = store(&db).await;
    assert_eq!(account(&store, &db, 1).await.username(), "annie");
    assert!(
        store
            .find_in(&db, AccountId::new(2))
            .await
            .expect("find")
            .is_none(),
        "a user the old version deleted is gone"
    );
    assert_eq!(account(&store, &db, 3).await.username(), "carl");
    close(database, db).await;
}

/// Once the legacy table lost `password_hash` (moved) or is gone, the import does nothing and the
/// check has nothing to report.
pub(super) async fn a_moved_table_is_left_alone(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    seed(&db, Shape::Drive, &[Legacy::new(1, "anna")]).await;
    let manager = SchemaManager::new(&db);
    import(Shape::Drive).run(&manager).await.expect("import");
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new(USERS))
                .drop_column(Alias::new("password_hash"))
                .to_owned(),
        )
        .await
        .expect("drop the moved column");
    execute(&db, &format!("UPDATE {USERS} SET username = 'annie'")).await;
    assert_eq!(
        import(Shape::Drive).run(&manager).await.expect("run"),
        AccountImportOutcome::AlreadyMoved
    );
    assert_eq!(
        check(&import(Shape::Drive), &db).await.expect("check"),
        AccountImportCheck::AlreadyMoved
    );
    assert_eq!(
        account(&store(&db).await, &db, 1).await.username(),
        "anna",
        "the account table is the truth now"
    );
    manager
        .drop_table(Table::drop().table(Alias::new(USERS)).to_owned())
        .await
        .expect("drop");
    assert_eq!(
        import(Shape::Drive).run(&manager).await.expect("run"),
        AccountImportOutcome::AlreadyMoved
    );
    close(database, db).await;
}

/// The import never lowers the account table's counter: one already past the legacy high-water
/// mark stays, and the next registration takes it.
pub(super) async fn a_higher_account_counter_is_kept(backend: Backend) {
    let (database, db) = open(backend, Shape::Drive).await;
    seed(
        &db,
        Shape::Drive,
        &[Legacy::new(1, "anna"), Legacy::new(2, "bert")],
    )
    .await;
    let raise = match db.get_database_backend() {
        sea_orm::DatabaseBackend::Postgres => {
            format!("SELECT setval(pg_get_serial_sequence('{TABLE}', 'id'), 50, false)")
        }
        sea_orm::DatabaseBackend::MySql => format!("ALTER TABLE {TABLE} AUTO_INCREMENT = 50"),
        _ => format!("INSERT INTO sqlite_sequence (name, seq) VALUES ('{TABLE}', 49)"),
    };
    execute(&db, &raise).await;
    import(Shape::Drive)
        .run(&SchemaManager::new(&db))
        .await
        .expect("import");
    assert_eq!(
        register(&store(&db).await, &db, "carl").await.id().get(),
        50,
        "the counter stays where it was"
    );
    close(database, db).await;
}
