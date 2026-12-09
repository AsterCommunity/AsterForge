//! `AccountStore::create`: the new row, taken keys and concurrent registrations.

use super::*;

/// The account comes back locked, as the insert wrote it: active, session version 1, the chosen
/// standing, created at the clock read after the insert. Activation pending means no sign-in.
pub(super) async fn a_new_account_is_returned_locked(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    clock.set(at(T0 + 5));
    let (username, email, password) = (
        name("Carol"),
        address("Carol@Example.com"),
        hash("pw").await,
    );
    let (account, held_id, locked_at) = with_transaction(&AuthConnection::new(&db), async |auth| {
        let Created::Held(held) = store
            .create(
                auth,
                NewAccount {
                    username: &username,
                    email: &email,
                    password: &password,
                    standing: NewStanding::AwaitingActivation,
                    must_change_password: true,
                },
            )
            .await?
        else {
            panic!("a new account");
        };
        Ok::<_, AccountStoreError>((
            held.account().clone(),
            held.auth().account(),
            held.locked_at(),
        ))
    })
    .await
    .expect("create");
    assert_eq!(held_id, account.id(), "the witness names the new row");
    assert_eq!(locked_at, at(T0 + 5));
    assert_eq!(account.created_at(), at(T0 + 5));
    assert_eq!(account.username(), "carol");
    assert_eq!(account.email(), "carol@example.com");
    assert_eq!(
        account.standing(),
        aster_forge_auth::accounts::EmailStanding::AwaitingActivation
    );
    assert_eq!(
        account.status(),
        aster_forge_auth::accounts::AccountStatus::Active
    );
    assert_eq!(account.session_version().value(), 1);
    assert!(account.has_password());
    assert!(account.must_change_password());
    assert!(!account.may_sign_in(), "awaiting activation");
    assert_eq!(
        store.find_in(&db, account.id()).await.expect("find"),
        Some(account.clone()),
        "committed as returned"
    );
    assert_eq!(
        store
            .find_public_in(&db, account.public_id())
            .await
            .expect("find"),
        Some(account.clone())
    );
    assert_eq!(
        stored_hash(&db, account.id()).await.as_deref(),
        Some(password.as_str())
    );

    let assumed = create_with(
        &db,
        &store,
        "dave",
        "dave@example.com",
        NewStanding::Assumed,
    )
    .await
    .account();
    assert_eq!(
        assumed.standing(),
        aster_forge_auth::accounts::EmailStanding::Assumed
    );
    assert!(assumed.may_sign_in());
    assert!(!assumed.must_change_password());
    assert_ne!(assumed.id(), account.id());
    assert_ne!(assumed.public_id(), account.public_id());
    let debug = format!("{account:?}");
    assert!(
        !debug.contains("carol") && !debug.contains("argon2"),
        "Debug hides the name and address: {debug}"
    );
    close(database, db).await;
}

/// A taken username (any account's) or a taken address (a live account's) is an outcome, with
/// nothing written; with both taken it is the username.
pub(super) async fn taken_names_and_addresses_are_outcomes(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    alice(&db, &store).await;
    assert!(matches!(
        create_with(
            &db,
            &store,
            "alice",
            "other@example.com",
            NewStanding::Assumed
        )
        .await,
        Made::UsernameTaken
    ));
    assert!(matches!(
        create_with(
            &db,
            &store,
            "ALICE",
            "other@example.com",
            NewStanding::Assumed
        )
        .await,
        Made::UsernameTaken
    ));
    assert!(matches!(
        create_with(
            &db,
            &store,
            "other",
            "ALICE@example.com",
            NewStanding::Assumed
        )
        .await,
        Made::EmailTaken
    ));
    assert!(matches!(
        create_with(
            &db,
            &store,
            "alice",
            "alice@example.com",
            NewStanding::Assumed
        )
        .await,
        Made::UsernameTaken
    ));
    assert_eq!(row_count(&db).await, 1, "nothing was written");
    close(database, db).await;
}

/// A refused create ends no transaction: the product's own statements still run in it, and it
/// commits (`PostgreSQL` would abort the transaction on a failed `INSERT`).
pub(super) async fn a_refused_create_leaves_the_transaction_usable(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let (username, email, password) = (name("alice"), address("new@example.com"), hash("pw").await);
    with_transaction(&AuthConnection::new(&db), async |auth| {
        let txn = auth.transaction();
        let outcome = store
            .create(
                auth,
                NewAccount {
                    username: &username,
                    email: &email,
                    password: &password,
                    standing: NewStanding::Assumed,
                    must_change_password: false,
                },
            )
            .await?;
        assert!(matches!(outcome, Created::UsernameTaken));
        txn.execute_sql(&format!(
            "UPDATE {TABLE} SET must_change_password = {} WHERE id = {}",
            sql_true(txn.get_database_backend()),
            alice.id()
        ))
        .await
        .map_err(aster_forge_db::DbError::from)?;
        Ok::<_, AccountStoreError>(())
    })
    .await
    .expect("the transaction commits");
    let alice = store
        .find_in(&db, alice.id())
        .await
        .expect("find")
        .expect("alice");
    assert!(
        alice.must_change_password(),
        "the product's write committed"
    );
    close(database, db).await;
}

fn sql_true(backend: DatabaseBackend) -> &'static str {
    match backend {
        DatabaseBackend::Postgres => "TRUE",
        _ => "1",
    }
}

/// The key eight racing registrations share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shared {
    Username,
    Email,
}

/// Eight registrations that share one key race, each on its own connection after a barrier:
/// exactly one account is created, and every other attempt reports that key as taken. On
/// `SQLite` a loser may also fail as busy (the writer lock), read from the structured kind.
async fn race_on(backend: Backend, shared: Shared) {
    let (database, db, store, _clock) = open(backend).await;
    let password = hash("pw").await;
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let connections = independent_connections(&database, 8).await;
    let tasks: Vec<_> = connections
        .into_iter()
        .enumerate()
        .map(|(index, db)| {
            let (store, barrier, password) = (store.clone(), barrier.clone(), password.clone());
            tokio::spawn(async move {
                let (username, email) = match shared {
                    Shared::Username => {
                        (name("erin"), address(&format!("erin{index}@example.com")))
                    }
                    Shared::Email => (name(&format!("erin{index}")), address("erin@example.com")),
                };
                barrier.wait().await;
                let result = with_transaction(&AuthConnection::new(&db), async |auth| {
                    Ok::<_, AccountStoreError>(
                        match store
                            .create(
                                auth,
                                NewAccount {
                                    username: &username,
                                    email: &email,
                                    password: &password,
                                    standing: NewStanding::Assumed,
                                    must_change_password: false,
                                },
                            )
                            .await?
                        {
                            Created::Held(held) => Made::New(held.account().clone()),
                            Created::UsernameTaken => Made::UsernameTaken,
                            Created::EmailTaken => Made::EmailTaken,
                        },
                    )
                })
                .await;
                db.close().await.expect("close");
                result
            })
        })
        .collect();
    let mut created = 0;
    for task in tasks {
        match (task.await.expect("task"), shared) {
            (Ok(Made::New(_)), _) => created += 1,
            (Ok(Made::UsernameTaken), Shared::Username) | (Ok(Made::EmailTaken), Shared::Email) => {
            }
            (Ok(other), _) => panic!("{shared:?} is the only shared key: {other:?}"),
            (Err(error), _) => assert!(
                db.get_database_backend() == DatabaseBackend::Sqlite
                    && matches!(
                        &error,
                        AccountStoreError::Database(error)
                            if error.database_error_kind()
                                == Some(aster_forge_db::DatabaseErrorKind::LockTimeout)
                    ),
                "only a busy SQLite contender may fail: {error:?}"
            ),
        }
    }
    assert_eq!(created, 1, "exactly one account");
    assert_eq!(row_count(&db).await, 1);
    close(database, db).await;
}

/// Eight registrations of one name race: one account, every other attempt `UsernameTaken`.
pub(super) async fn concurrent_creates_of_one_name_have_one_winner(backend: Backend) {
    race_on(backend, Shared::Username).await;
}

/// Eight registrations of one address under different names race: one account, every other
/// attempt `EmailTaken`.
pub(super) async fn concurrent_creates_of_one_address_have_one_winner(backend: Backend) {
    race_on(backend, Shared::Email).await;
}

/// Rows written with explicit ids ahead of the table's id sequence (a copy that did not set it,
/// on `PostgreSQL`) never make a registration a taken name or address: `create` tries again with
/// new keys, and when both attempts meet such rows the error is retryable, and a later attempt
/// passes them. `MySQL` and `SQLite` move their counters past explicit ids, so there the first
/// attempt succeeds.
pub(super) async fn a_lagging_id_sequence_is_retried(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    for offset in [1, 2] {
        let public_id = aster_forge_auth::shared::AccountPublicId::generate();
        execute(
            &db,
            &format!(
                "INSERT INTO {TABLE} (id, public_id, username, email, email_standing, status, \
                 must_change_password, session_version, created_at, updated_at) \
                 SELECT {}, '{public_id}', 'copied{offset}', 'copied{offset}@example.com', \
                 email_standing, status, must_change_password, session_version, created_at, \
                 updated_at FROM {TABLE} WHERE id = {}",
                alice.id().get() + offset,
                alice.id()
            ),
        )
        .await;
    }
    let (username, email, password) = (name("bobby"), address("bob@example.com"), hash("pw").await);
    let attempt = async || {
        with_transaction(&AuthConnection::new(&db), async |auth| {
            Ok::<_, AccountStoreError>(
                match store
                    .create(
                        auth,
                        NewAccount {
                            username: &username,
                            email: &email,
                            password: &password,
                            standing: NewStanding::Assumed,
                            must_change_password: false,
                        },
                    )
                    .await?
                {
                    Created::Held(held) => Made::New(held.account().clone()),
                    Created::UsernameTaken => Made::UsernameTaken,
                    Created::EmailTaken => Made::EmailTaken,
                },
            )
        })
        .await
    };
    let first = attempt().await;
    if db.get_database_backend() == DatabaseBackend::Postgres {
        assert!(
            matches!(&first, Err(error @ AccountStoreError::GeneratedKeyTaken) if error.is_retryable()),
            "both attempts met a copied id: {first:?}"
        );
        let bob = attempt().await.expect("the retry").account();
        assert!(bob.id().get() > alice.id().get() + 2, "past the copied ids");
    } else {
        let bob = first.expect("create").account();
        assert!(bob.id().get() > alice.id().get() + 2, "past the copied ids");
    }
    assert_eq!(row_count(&db).await, 4);
    close(database, db).await;
}
