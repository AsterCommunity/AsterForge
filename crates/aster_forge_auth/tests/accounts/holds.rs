//! Username holds: a registration with a taken address holds the name it tried, so registering
//! the name again answers as it would after a registration with a free address (design §5.1, 47
//! 2026-12-09).

use super::*;

/// What a registration did: an account, a held name, or a taken name.
#[derive(Debug, PartialEq, Eq)]
enum Registered {
    Account,
    /// The address was taken; the name is held for the store's window (an hour here), or only
    /// claimed when not held.
    NameHeld,
    UsernameTaken,
}

/// Registers `username` with `email` in its own transaction; on a taken address, holds the name
/// when `hold`.
async fn register(
    db: &DatabaseConnection,
    store: &AccountStore,
    username: &str,
    email: &str,
    hold: bool,
) -> Registered {
    let (username, email, password) = (name(username), address(email), hash("pw").await);
    with_transaction(&AuthConnection::new(db), async |auth| {
        Ok::<_, AccountStoreError>(
            match store
                .create(
                    auth,
                    NewAccount {
                        username: &username,
                        email: &email,
                        password: &password,
                        standing: NewStanding::AwaitingActivation,
                        must_change_password: false,
                    },
                )
                .await?
            {
                Created::Held(_) => Registered::Account,
                Created::EmailTaken(taken) => {
                    if hold {
                        let owner = store.hold_in(taken).await?;
                        assert_eq!(owner.as_str(), email.as_str(), "the taken address");
                    }
                    Registered::NameHeld
                }
                Created::UsernameTaken => Registered::UsernameTaken,
            },
        )
    })
    .await
    .expect("register")
}

/// The probe "register (name, an address), then the name again" answers alike whether the address
/// was free (an account has the name) or taken (a hold has it). A claim alone holds nothing. An
/// expired hold counts until the upkeep deletes it.
pub(super) async fn a_hold_answers_as_an_account_would(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let _alice = alice(&db, &store).await;
    let hours = |n: i64| clock.set(at(T0 + 3600 * n));

    // A free address, then the name again.
    assert_eq!(
        register(&db, &store, "carol", "carol@example.com", true).await,
        Registered::Account
    );
    assert_eq!(
        register(&db, &store, "carol", "carol2@example.com", true).await,
        Registered::UsernameTaken
    );
    // A taken address, then the name again: the same answer.
    assert_eq!(
        register(&db, &store, "bobby", "alice@example.com", true).await,
        Registered::NameHeld
    );
    assert_eq!(
        register(&db, &store, "bobby", "bobby@example.com", true).await,
        Registered::UsernameTaken,
        "the hold answers as an account would"
    );
    // Without the hold, the claim's placeholder holds nothing.
    assert_eq!(
        register(&db, &store, "dave", "alice@example.com", false).await,
        Registered::NameHeld
    );
    assert_eq!(
        register(&db, &store, "dave", "dave@example.com", true).await,
        Registered::Account,
        "a claim alone holds nothing"
    );

    // An expired hold counts until the upkeep deletes it (`AccountFlows::delete_unactivated`,
    // tested with the flows), as an account that never activated keeps its name until the upkeep
    // removes it.
    hours(1);
    assert_eq!(
        register(&db, &store, "bobby", "bobby@example.com", true).await,
        Registered::UsernameTaken,
        "an expired hold counts until the upkeep deletes it"
    );
    close(database, db).await;
}

/// Holds `username` (registered with alice's taken address) in a transaction on `conn` that stays
/// open until `release` is notified; `held` is notified once the hold is written, or once the
/// name is only claimed when not `then_hold`.
#[cfg(feature = "database-container-tests")]
fn hold_open(
    conn: DatabaseConnection,
    store: AccountStore,
    username: &'static str,
    then_hold: bool,
    held: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (username, email, password) = (
            name(username),
            address("alice@example.com"),
            hash("pw").await,
        );
        with_transaction(&AuthConnection::new(&conn), async |auth| {
            let Created::EmailTaken(taken) = store
                .create(
                    auth,
                    NewAccount {
                        username: &username,
                        email: &email,
                        password: &password,
                        standing: NewStanding::AwaitingActivation,
                        must_change_password: false,
                    },
                )
                .await?
            else {
                panic!("alice's address is taken");
            };
            if then_hold {
                store.hold_in(taken).await?;
            }
            held.notify_one();
            release.notified().await;
            Ok::<_, AccountStoreError>(())
        })
        .await
        .expect("the hold commits");
        conn.close().await.expect("close");
    })
}

/// A registration of a name another registration holds, still uncommitted, waits for it and then
/// answers "username taken", as it would for an account being inserted (`PostgreSQL` and `MySQL`;
/// `SQLite` serializes writers). Without the claim first, `PostgreSQL` would not see the
/// uncommitted hold, and the second registration would create the account.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_concurrent_create_of_a_held_name_waits(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let _alice = alice(&db, &store).await;
    let mut connections = independent_connections(&database, 2).await;
    let second = connections.pop().expect("second");
    let first = connections.pop().expect("first");
    let first_store = ready_store(&first, clock.clone()).await;
    let second_store = ready_store(&second, clock.clone()).await;
    let (held, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let holding = hold_open(
        first,
        first_store,
        "bobby",
        true,
        held.clone(),
        release.clone(),
    );
    held.notified().await;
    let session = Session::of(&second).await.unwrap().expect("not SQLite");
    let mut task = tokio::spawn(async move {
        let answer = register(&second, &second_store, "bobby", "bobby@example.com", true).await;
        second.close().await.expect("close");
        answer
    });
    wait_for_lock_waiter(&db, &[session], &mut task, "the second registration waits").await;
    release.notify_one();
    holding.await.expect("holding");
    assert_eq!(
        task.await.expect("task"),
        Registered::UsernameTaken,
        "the held name answers \"username taken\""
    );
    close(database, db).await;
}

/// Eight registrations with the same taken address under different names, at once, all answer
/// `EmailTaken`, with no deadlock and no error (`PostgreSQL` and `MySQL`).
#[cfg(feature = "database-container-tests")]
pub(super) async fn registrations_with_one_taken_address_do_not_deadlock(backend: Backend) {
    let (database, db, store, clock) = open(backend).await;
    let _alice = alice(&db, &store).await;
    let connections = independent_connections(&database, 8).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(connections.len()));
    let mut tasks = Vec::new();
    for (index, conn) in connections.into_iter().enumerate() {
        let store = ready_store(&conn, clock.clone()).await;
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            let answer = register(
                &conn,
                &store,
                &format!("probe{index}"),
                "alice@example.com",
                true,
            )
            .await;
            conn.close().await.expect("close");
            answer
        }));
    }
    for task in tasks {
        assert_eq!(task.await.expect("no deadlock"), Registered::NameHeld);
    }
    close(database, db).await;
}
