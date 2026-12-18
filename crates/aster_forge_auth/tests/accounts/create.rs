//! The store's one writer of a new account (`AccountStore::create_row`, through
//! `accounts::test_support::create_account`): the new row, taken keys and concurrent registrations.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// The account comes back locked, as the insert wrote it: active, assumed, without a registration
/// window (only a registration awaits activation), session version 1, created at the clock read
/// after the insert.
pub(super) async fn a_new_account_is_returned_locked(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    clock.set(at(T0 + 5));
    let (username, email, password) = (
        name("Carol"),
        address("Carol@Example.com"),
        hash("pw").await,
    );
    let (account, held_id, locked_at) = with_transaction(&AuthConnection::new(&db), async |auth| {
        let Created::Held(held) = create_account(
            &store,
            auth,
            NewAccount {
                username: &username,
                email: &email,
                password: &aster_forge_auth::accounts::test_support::new_password_hash(
                    password.clone(),
                ),
                must_change_password: true,
                status: aster_forge_auth::accounts::AccountStatus::Active,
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
        aster_forge_auth::accounts::EmailStanding::Assumed
    );
    assert_eq!(account.registration_expires_at(), None);
    assert_eq!(
        account.status(),
        aster_forge_auth::accounts::AccountStatus::Active
    );
    assert_eq!(account.session_version().value(), 1);
    assert!(account.has_password());
    assert!(account.must_change_password());
    assert!(account.may_sign_in(), "assumed and active");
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

    let assumed = create_with(&db, &store, "dave", "dave@example.com")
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
        create_with(&db, &store, "alice", "other@example.com").await,
        Made::UsernameTaken
    ));
    assert!(matches!(
        create_with(&db, &store, "ALICE", "other@example.com").await,
        Made::UsernameTaken
    ));
    assert!(matches!(
        create_with(&db, &store, "other", "ALICE@example.com").await,
        Made::EmailTaken
    ));
    assert!(matches!(
        create_with(&db, &store, "alice", "alice@example.com").await,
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
        let outcome = create_account(
            &store,
            auth,
            NewAccount {
                username: &username,
                email: &email,
                password: &aster_forge_auth::accounts::test_support::new_password_hash(
                    password.clone(),
                ),
                must_change_password: false,
                status: aster_forge_auth::accounts::AccountStatus::Active,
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
                        match create_account(
                            &store,
                            auth,
                            NewAccount {
                                username: &username,
                                email: &email,
                                password:
                                    &aster_forge_auth::accounts::test_support::new_password_hash(
                                        password.clone(),
                                    ),
                                must_change_password: false,
                                status: aster_forge_auth::accounts::AccountStatus::Active,
                            },
                        )
                        .await?
                        {
                            Created::Held(held) => Made::New(held.account().clone()),
                            Created::UsernameTaken => Made::UsernameTaken,
                            Created::EmailTaken(_) => Made::EmailTaken,
                            Created::SignInAgain | Created::Refused => {
                                unreachable!("no actor, no hook")
                            }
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

/// Rows written with explicit ids ahead of the table's id sequence (a copy that did not set it, on
/// `PostgreSQL`) never make a registration a taken name or address: `create_row` tries again with
/// new keys, and when both attempts meet such rows the error is retryable, and a later attempt
/// passes them. `MySQL` and `SQLite` move their counters past explicit ids, so there the first
/// attempt succeeds.
pub(super) async fn a_lagging_id_sequence_is_retried(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    for offset in [1, 2] {
        let public_id = aster_forge_auth::AccountPublicId::generate();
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
                match create_account(
                    &store,
                    auth,
                    NewAccount {
                        username: &username,
                        email: &email,
                        password: &aster_forge_auth::accounts::test_support::new_password_hash(
                            password.clone(),
                        ),
                        must_change_password: false,
                        status: aster_forge_auth::accounts::AccountStatus::Active,
                    },
                )
                .await?
                {
                    Created::Held(held) => Made::New(held.account().clone()),
                    Created::UsernameTaken => Made::UsernameTaken,
                    Created::EmailTaken(_) => Made::EmailTaken,
                    Created::SignInAgain | Created::Refused => unreachable!("no actor, no hook"),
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

/// Why a holder's transaction ended without committing.
#[cfg(feature = "database-container-tests")]
#[derive(Debug)]
enum Ended {
    Store(AccountStoreError),
    RolledBack,
}

#[cfg(feature = "database-container-tests")]
impl From<aster_forge_db::DbError> for Ended {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Store(AccountStoreError::from(error))
    }
}

#[cfg(feature = "database-container-tests")]
impl From<AccountStoreError> for Ended {
    fn from(error: AccountStoreError) -> Self {
        Self::Store(error)
    }
}

#[cfg(feature = "database-container-tests")]
impl std::fmt::Display for Ended {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "the holder's create failed: {error}"),
            Self::RolledBack => formatter.write_str("the holder rolled back"),
        }
    }
}

/// Creates `username` (`<username>@example.com`) in its own transaction on `db`.
#[cfg(feature = "database-container-tests")]
async fn create_on(db: &DatabaseConnection, store: &AccountStore, username: &str) {
    let (username, email, password) = (
        name(username),
        address(&format!("{username}@example.com")),
        hash("pw").await,
    );
    with_transaction(&AuthConnection::new(db), async |auth| {
        let created = create_account(
            store,
            auth,
            NewAccount {
                username: &username,
                email: &email,
                password: &aster_forge_auth::accounts::test_support::new_password_hash(
                    password.clone(),
                ),
                must_change_password: false,
                status: aster_forge_auth::accounts::AccountStatus::Active,
            },
        )
        .await?;
        assert!(matches!(created, Created::Held(_)), "a new account");
        Ok::<_, AccountStoreError>(())
    })
    .await
    .expect("created");
}

/// The first-account rows, by their `created_at`.
#[cfg(feature = "database-container-tests")]
async fn first_account_rows(db: &DatabaseConnection) -> Vec<DateTime<Utc>> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT created_at FROM aster_forge_auth_first_account",
    ))
    .await
    .expect("query")
    .iter()
    .map(|row| row.try_get_by_index(0).expect("created_at"))
    .collect()
}

/// Two first accounts at once (`PostgreSQL` and `MySQL`): the second one's first-account write
/// waits for the first transaction. After its commit there is one row, the first account's;
/// after its rollback, the second writes its own. Either way the second account is created.
#[cfg(feature = "database-container-tests")]
pub(super) async fn concurrent_first_accounts_record_once(backend: Backend) {
    for commits in [true, false] {
        let (database, db, _store, clock) = open(backend).await;
        let mut connections = independent_connections(&database, 2).await;
        let second = connections.pop().expect("second");
        let first = connections.pop().expect("first");
        let first_store = ready_store(&first, clock.clone()).await;
        let second_store = ready_store(&second, clock.clone()).await;
        let (created, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let holding = {
            let (created, release) = (created.clone(), release.clone());
            let (username, email, password) = (
                name("alice"),
                address("alice@example.com"),
                hash("pw").await,
            );
            tokio::spawn(async move {
                let ended = with_transaction(&AuthConnection::new(&first), async |auth| {
                    let made = create_account(
                        &first_store,
                        auth,
                        NewAccount {
                            username: &username,
                            email: &email,
                            password: &aster_forge_auth::accounts::test_support::new_password_hash(
                                password.clone(),
                            ),
                            must_change_password: false,
                            status: aster_forge_auth::accounts::AccountStatus::Active,
                        },
                    )
                    .await?;
                    assert!(matches!(made, Created::Held(_)), "alice is new");
                    created.notify_one();
                    release.notified().await;
                    if commits {
                        Ok(())
                    } else {
                        Err(Ended::RolledBack)
                    }
                })
                .await;
                first.close().await.expect("close");
                ended
            })
        };
        created.notified().await;
        clock.set(at(T0 + 60));
        let session = Session::of(&second).await.unwrap().expect("not SQLite");
        let mut task = tokio::spawn(async move {
            create_on(&second, &second_store, "bobby").await;
            second.close().await.expect("close");
        });
        wait_for_lock_waiter(
            &db,
            &[session],
            &mut task,
            "the second first account waits for the first",
        )
        .await;
        release.notify_one();
        let ended = holding.await.expect("holding");
        assert_eq!(ended.is_ok(), commits, "{ended:?}");
        task.await.expect("bobby is created");
        assert_eq!(
            first_account_rows(&db).await,
            [at(if commits { T0 } else { T0 + 60 })],
            "one row: the first account's when it committed, else the second's"
        );
        close(database, db).await;
    }
}

/// What a creation answered, without its witness.
#[cfg(feature = "database-container-tests")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answered {
    New,
    UsernameTaken,
    EmailTaken,
}

/// Creates `username` with `email` on `db` in a transaction that stays open until the returned
/// sender fires (or is dropped), then rolls back. The receiver gets the answer, or the error, as
/// soon as the creation is done.
#[cfg(feature = "database-container-tests")]
fn open_creation(
    db: DatabaseConnection,
    store: AccountStore,
    (username, email): (&'static str, &'static str),
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Receiver<Result<Answered, String>>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (answer, answered) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let (username, email, password) = (name(username), address(email), hash("pw").await);
        let (mut answer, mut released) = (Some(answer), Some(released));
        let ended = with_transaction(&AuthConnection::new(&db), async |auth| {
            let created = create_account(
                &store,
                auth,
                NewAccount {
                    username: &username,
                    email: &email,
                    password: &aster_forge_auth::accounts::test_support::new_password_hash(
                        password.clone(),
                    ),
                    must_change_password: false,
                    status: aster_forge_auth::accounts::AccountStatus::Active,
                },
            )
            .await;
            let sent = answer.take().expect("one answer").send(match &created {
                Ok(Created::Held(_)) => Ok(Answered::New),
                Ok(Created::UsernameTaken) => Ok(Answered::UsernameTaken),
                Ok(Created::EmailTaken(_)) => Ok(Answered::EmailTaken),
                Ok(Created::SignInAgain | Created::Refused) => unreachable!("no actor, no hook"),
                Err(error) => Err(format!("{error:?}")),
            });
            assert!(sent.is_ok(), "the test waits for the answer");
            // Kept until the release: a new account's witness holds its row.
            let _created = created?;
            let _released = released.take().expect("one release").await;
            Err::<(), _>(Ended::RolledBack)
        })
        .await;
        assert!(matches!(ended, Err(Ended::RolledBack)), "{ended:?}");
        db.close().await.expect("close");
    });
    (task, answered, release)
}

/// Open creations hold up no unrelated one (#663; `PostgreSQL` and `MySQL`). Three transactions
/// stay open: one created `pppp`, one found the name `mmmm` taken, one alice's address. On
/// `MySQL` a refused insert locks the taken key's index entry and the gap before it until the
/// transaction ends, so a creation whose name or address sorts into such a gap (`bert` before
/// `mmmm`, `aaaa@example.com` before `alice@example.com`) waited for it; the creation now reads
/// the keys and never inserts a taken one. Creations below, between and after every key (`oooo`
/// right before the uncommitted `pppp`), on a connection whose lock waits end at once, are all
/// created while the three stay open.
#[cfg(feature = "database-container-tests")]
pub(super) async fn open_creations_hold_up_no_unrelated_one(backend: Backend) {
    use aster_forge_db::testing::lock_wait::short_lock_waits;

    let (database, db, store, clock) = open(backend).await;
    alice(&db, &store).await;
    create_with(&db, &store, "mmmm", "mmmm@example.com").await;
    let mut connections = independent_connections(&database, 4).await;
    let contender = connections.pop().expect("contender");
    short_lock_waits(&contender)
        .await
        .expect("short lock waits");
    let contender_store = ready_store(&contender, clock.clone()).await;
    let mut open = Vec::new();
    for (keys, expected) in [
        (("pppp", "pppp@example.com"), Answered::New),
        (("mmmm", "other@example.com"), Answered::UsernameTaken),
        (("nnnn", "alice@example.com"), Answered::EmailTaken),
    ] {
        let holder = connections.pop().expect("a holder");
        let holder_store = ready_store(&holder, clock.clone()).await;
        let (task, answered, release) = open_creation(holder, holder_store, keys);
        assert_eq!(answered.await.expect("an answer"), Ok(expected), "{keys:?}");
        open.push((task, release));
    }
    for (username, email) in [
        ("aaaa", "aaaa@example.com"),
        ("bert", "bert@example.com"),
        ("oooo", "oooo@example.com"),
        ("zzzz", "zzzz@example.com"),
    ] {
        let (username, email, password) = (name(username), address(email), hash("pw").await);
        let created = with_transaction(&AuthConnection::new(&contender), async |auth| {
            Ok::<_, AccountStoreError>(matches!(
                create_account(
                    &contender_store,
                    auth,
                    NewAccount {
                        username: &username,
                        email: &email,
                        password: &aster_forge_auth::accounts::test_support::new_password_hash(
                            password.clone(),
                        ),
                        must_change_password: false,
                        status: aster_forge_auth::accounts::AccountStatus::Active,
                    },
                )
                .await?,
                Created::Held(_)
            ))
        })
        .await;
        assert!(
            matches!(created, Ok(true)),
            "{} is created while the other creations stay open, without waiting for them: \
             {created:?}",
            username.as_str()
        );
    }
    for (task, release) in open {
        release.send(()).expect("the holder waits");
        task.await.expect("holder");
    }
    contender.close().await.expect("close");
    assert_eq!(row_count(&db).await, 6, "alice, mmmm and the four new ones");
    close(database, db).await;
}
