//! Username holds: a registration with a taken address holds the name it tried, so registering
//! the name again answers as it would after a registration with a free address (design §5.1, 47
//! 2026-12-09).

use std::num::NonZeroU32;
use std::time::Duration;

use super::*;

/// How long the tests hold a name.
const HOUR: Duration = Duration::from_secs(3600);

/// What a registration did: an account, a held name, or a taken name.
#[derive(Debug, PartialEq, Eq)]
enum Registered {
    Account,
    /// The address was taken; the name is held for [`HOUR`] (or claimed only, when not held).
    NameHeld,
    UsernameTaken,
}

/// Registers `username` with `email` in its own transaction; on a taken address, holds the name
/// for [`HOUR`] when `hold`.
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
                        let owner = store.hold_in(taken, HOUR).await?;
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
/// was free (an account has the name) or taken (a hold has it). A claim alone holds nothing. The
/// hold ends at its lifetime, and the upkeep deletes it and the placeholders every `create` leaves,
/// keeping a live hold.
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

    // The hold lasts its lifetime, to the microsecond.
    clock.set(at(T0 + 3599));
    assert_eq!(
        register(&db, &store, "bobby", "bobby@example.com", true).await,
        Registered::UsernameTaken,
        "still held a second before it expires"
    );
    hours(1);
    assert_eq!(
        register(&db, &store, "bobby", "bobby@example.com", true).await,
        Registered::Account,
        "the hold ends at its lifetime"
    );
    assert_eq!(
        register(&db, &store, "erin", "alice@example.com", true).await,
        Registered::NameHeld,
        "a hold taken now"
    );
    let deleted = store
        .delete_expired_holds(NonZeroU32::new(100).expect("limit"))
        .await
        .expect("upkeep");
    assert_eq!(
        deleted, 4,
        "alice's, carol's and dave's placeholders and bobby's expired hold; erin's lives"
    );
    assert_eq!(
        register(&db, &store, "erin", "erin@example.com", true).await,
        Registered::UsernameTaken,
        "a live hold survives the upkeep"
    );
    assert_eq!(
        register(&db, &store, "frank", "frank@example.com", true).await,
        Registered::Account
    );
    hours(2);
    assert_eq!(
        store
            .delete_expired_holds(NonZeroU32::new(1).expect("limit"))
            .await
            .expect("upkeep"),
        1,
        "the limit bounds a run: frank's placeholder and erin's expired hold wait"
    );
    close(database, db).await;
}

/// A registration of a name another registration holds, still uncommitted, waits for it and then
/// answers "username taken", as it would for an account being inserted (`PostgreSQL` and `MySQL`;
/// `SQLite` serializes writers). Without the claim first, `PostgreSQL` would not see the
/// uncommitted hold, and the second registration would create the account.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_concurrent_create_of_a_held_name_waits(backend: Backend) {
    use tokio::sync::Notify;

    let (database, db, store, clock) = open(backend).await;
    let _alice = alice(&db, &store).await;
    let mut connections = independent_connections(&database, 2).await;
    let second = connections.pop().expect("second");
    let first = connections.pop().expect("first");
    let first_store = ready_store(&first, clock.clone()).await;
    let second_store = ready_store(&second, clock.clone()).await;
    let (held, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let holding = {
        let (held, release) = (held.clone(), release.clone());
        tokio::spawn(async move {
            let (username, email, password) = (
                name("bobby"),
                address("alice@example.com"),
                hash("pw").await,
            );
            with_transaction(&AuthConnection::new(&first), async |auth| {
                let Created::EmailTaken(taken) = first_store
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
                first_store.hold_in(taken, HOUR).await?;
                held.notify_one();
                release.notified().await;
                Ok::<_, AccountStoreError>(())
            })
            .await
            .expect("the hold commits");
            first.close().await.expect("close");
        })
    };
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
