//! The accounts set, the table's byte-exact columns and rows the store never writes.

/// The username hold table every creation (`AccountStore::create_row`) claims its name in.
const HOLDS: &str = "aster_forge_auth_username_holds";
/// The table whose one row says an account was created or imported once.
const FIRST_ACCOUNT: &str = "aster_forge_auth_first_account";
/// The invitations an administrator issued (#683).
const INVITATIONS: &str = "aster_forge_auth_invitations";

use super::*;

/// The accounts set creates the account and session tables, and the store connects from its
/// `ForgeReady`.
pub(super) async fn the_accounts_set_makes_the_store_ready(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = migrate(&db, Arc::new(ManualClock::new(at(T0))))
        .await
        .expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(TableSpec::table)
            .collect::<Vec<_>>(),
        [
            TABLE,
            aster_forge_auth::SESSIONS_TABLE,
            aster_forge_auth::PENDING_SIGN_INS_TABLE,
            HOLDS,
            FIRST_ACCOUNT,
            INVITATIONS
        ]
    );
    let store = AccountStore::connect(&ready, ()).expect("store");
    assert!(
        !store.any_ever_in(&db).await.expect("any"),
        "no account yet"
    );
    close(database, db).await;
}

/// Without the accounts domain extended the store refuses to connect, naming the table and the
/// domain to extend; no account table exists.
pub(super) async fn without_the_accounts_domain_the_store_names_its_table(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(at(T0)))),
    )
    .await
    .expect("no domain");
    let error = AccountStore::connect(&ready, ()).expect_err("accounts not extended");
    assert_eq!(error.domain(), &ACCOUNTS_DOMAIN);
    assert_eq!(
        error.unverified(),
        [
            SchemaGap::Table(TABLE),
            SchemaGap::Table(aster_forge_auth::SESSIONS_TABLE),
            SchemaGap::Table(aster_forge_auth::PENDING_SIGN_INS_TABLE),
            SchemaGap::Table(HOLDS),
            SchemaGap::Table(FIRST_ACCOUNT),
            SchemaGap::Table(INVITATIONS)
        ]
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.auth.accounts`'s migrations"),
        "{error}"
    );
    assert!(!has_table(&db, TABLE).await);
    assert!(!has_table(&db, HOLDS).await);
    close(database, db).await;
}

/// The compared and unique columns are byte-exact on every backend (`ddl::binary_key`, which on
/// `MySQL` is `utf8mb4_0900_bin` instead of the case-folding, space-padding default): names and
/// addresses that differ only in case or a trailing space are distinct rows under the unique
/// indexes, and a lookup finds only the exact value.
pub(super) async fn compared_columns_are_byte_exact(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    for (rows, username, email) in [
        (2_i64, "Alice", "Alice@example.com"),
        (3, "alice ", "alice@example.com "),
    ] {
        let public_id = aster_forge_auth::AccountPublicId::generate();
        execute(
            &db,
            &format!(
                "INSERT INTO {TABLE} (public_id, username, email, email_standing, status, \
                 must_change_password, session_version, created_at, updated_at) \
                 SELECT '{public_id}', '{username}', '{email}', email_standing, status, \
                 must_change_password, session_version, created_at, updated_at \
                 FROM {TABLE} WHERE id = {}",
                alice.id()
            ),
        )
        .await;
        assert_eq!(row_count(&db).await, rows);
    }
    for login in ["alice", "alice@example.com"] {
        let identifier =
            aster_forge_validation::identity::login::LoginIdentifier::parse(login, &POLICY)
                .expect("login");
        let found = store
            .find_login_in(&db, &identifier)
            .await
            .expect("find")
            .expect("alice");
        assert_eq!(found.account().id(), alice.id(), "{login} finds only alice");
    }
    let fenced = db
        .execute_sql(&format!(
            "UPDATE {TABLE} SET must_change_password = must_change_password \
             WHERE status = 'Active' OR status = 'active ' OR email_standing = 'ASSUMED'"
        ))
        .await
        .expect("fenced update");
    assert_eq!(
        fenced.rows_affected(),
        0,
        "status and standing compare exactly"
    );
    close(database, db).await;
}

/// A row holding a value the store never writes is `CorruptRow`, naming the column, for every
/// read and lock of that account; other accounts are unaffected.
pub(super) async fn a_corrupt_row_is_refused_not_guessed(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let corrupt = |result: Result<Option<Account>, AccountStoreError>, column: &str| match result {
        Err(AccountStoreError::CorruptRow {
            account,
            column: found,
            problem,
        }) => {
            assert_eq!((account, found), (alice.id(), column));
            // The parse error is the source where there is one; a value the store never writes
            // has none to give.
            assert_eq!(
                matches!(problem, CorruptValue::PublicId(_)),
                column == "public_id",
                "{column}: {problem:?}"
            );
        }
        other => panic!("expected a corrupt {column}, got {other:?}"),
    };
    for (assignment, column) in [
        ("status = 'paused'", "status"),
        ("email_standing = 'verified'", "email_standing"),
        // Not written until accounts prepared in advance exist (#674).
        ("email_standing = 'awaiting_claim'", "email_standing"),
        ("email_standing = 'proven'", "email_standing"),
        (
            "email_standing = 'assumed', email_proven_at = created_at",
            "email_standing",
        ),
        ("public_id = 'not-a-uuid'", "public_id"),
        ("session_version = -1", "session_version"),
        ("session_version = 0", "session_version"),
        ("email = NULL", "email"),
        ("email_standing = NULL", "email_standing"),
    ] {
        execute(
            &db,
            &format!("UPDATE {TABLE} SET {assignment} WHERE id = {}", alice.id()),
        )
        .await;
        corrupt(store.find_in(&db, alice.id()).await, column);
        let lock = with_transaction(&AuthConnection::new(&db), async |auth| {
            store.lock(auth, alice.id()).await.map(|lock| match lock {
                AccountLock::Held(held) => Some(held.account().clone()),
                AccountLock::NotFound => None,
            })
        })
        .await;
        corrupt(lock, column);
        // Restore the row for the next case.
        execute(
            &db,
            &format!(
                "UPDATE {TABLE} SET status = 'active', email = 'alice@example.com', \
                 email_standing = 'assumed', \
                 email_proven_at = NULL, public_id = '{}', session_version = 1 WHERE id = {}",
                alice.public_id(),
                alice.id()
            ),
        )
        .await;
        assert_eq!(
            store.find_in(&db, alice.id()).await.expect("restored"),
            Some(alice.clone())
        );
    }
    assert_eq!(
        store.find_in(&db, bob.id()).await.expect("bob"),
        Some(bob),
        "only the corrupt row is refused"
    );
    close(database, db).await;
}
