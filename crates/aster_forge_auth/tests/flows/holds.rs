//! Username holds: a registration with a taken address holds the name it tried, so registering
//! the name again answers as it would after a registration with a free address (design §5.1, 47
//! 2026-12-09). The hold is the account flows' (`AccountFlows::register_in`), the one way to
//! write it.

use aster_forge_auth::flows::{FlowError, NewRegistration, NewStanding, Registration};
use aster_forge_validation::email::NormalizedEmail;

use super::*;

/// What a registration did: an account, a held name, or a taken name.
#[derive(Debug, PartialEq, Eq)]
enum Registered {
    Account,
    /// The address was taken; awaiting activation, the name is held for the policy's window (an
    /// hour here); assumed, it was only claimed.
    NameHeld,
    UsernameTaken,
}

/// The flows on `db`, reading the world's clock.
async fn stores_on(world: &World, db: &DatabaseConnection) -> AccountFlows<Hooks> {
    let ready = ready_on(db, &world.clock).await;
    let (flows, _worker) = AccountFlows::new(
        flow_stores(&ready, db, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
    );
    flows
}

/// Registers `username` with `email` in its own transaction on `db`, in `standing`: awaiting
/// activation, a taken address holds the name; assumed, it only claims it.
async fn register(
    db: &DatabaseConnection,
    flows: &AccountFlows<Hooks>,
    username: &str,
    email: &str,
    standing: NewStanding,
) -> Registered {
    let username = UsernamePolicy::ASCII_4_TO_16
        .parse(username)
        .expect("username");
    let email = NormalizedEmail::parse(email).expect("address");
    let password = hasher().hash_password("pw").await.expect("hash");
    with_transaction(&AuthConnection::new(db), async |auth| {
        let new = NewRegistration {
            username: &username,
            email: &email,
            password: &aster_forge_auth::accounts::test_support::new_password_hash(
                password.clone(),
            ),
            standing,
            request: &REQUEST,
        };
        Ok::<_, FlowError<HookFailed>>(match flows.register_in(auth, new).await? {
            Registration::Created { .. } => Registered::Account,
            Registration::AddressTaken(_) | Registration::EmailTaken => Registered::NameHeld,
            Registration::UsernameTaken => Registered::UsernameTaken,
        })
    })
    .await
    .expect("register")
}

/// The probe "register (name, an address), then the name again" answers alike whether the address
/// was free (an account has the name) or taken (a hold has it). A claim alone holds nothing. An
/// expired hold counts until the upkeep deletes it.
pub(super) async fn a_hold_answers_as_an_account_would(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    let stores = stores_on(&world, &world.db).await;
    let taken = "user1@example.com";

    // A free address, then the name again.
    assert_eq!(
        register(
            &world.db,
            &stores,
            "carol",
            "carol@example.com",
            NewStanding::AwaitingActivation
        )
        .await,
        Registered::Account
    );
    assert_eq!(
        register(
            &world.db,
            &stores,
            "carol",
            "carol2@example.com",
            NewStanding::AwaitingActivation
        )
        .await,
        Registered::UsernameTaken
    );
    // A taken address, then the name again: the same answer.
    assert_eq!(
        register(
            &world.db,
            &stores,
            "bobby",
            taken,
            NewStanding::AwaitingActivation
        )
        .await,
        Registered::NameHeld
    );
    assert_eq!(
        register(
            &world.db,
            &stores,
            "bobby",
            "bobby@example.com",
            NewStanding::AwaitingActivation
        )
        .await,
        Registered::UsernameTaken,
        "the hold answers as an account would"
    );
    // An assumed registration does not hold the name: the claim's placeholder holds nothing.
    assert_eq!(
        register(&world.db, &stores, "dave", taken, NewStanding::Assumed).await,
        Registered::NameHeld
    );
    assert_eq!(
        register(
            &world.db,
            &stores,
            "dave",
            "dave@example.com",
            NewStanding::AwaitingActivation
        )
        .await,
        Registered::Account,
        "a claim alone holds nothing"
    );
    // An expired hold counts until the upkeep deletes it, as an account that never activated
    // keeps its name until the upkeep removes it.
    world.clock.set(at(T0 + 3600));
    assert_eq!(
        register(
            &world.db,
            &stores,
            "bobby",
            "bobby@example.com",
            NewStanding::AwaitingActivation
        )
        .await,
        Registered::UsernameTaken,
        "an expired hold counts until the upkeep deletes it"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A registration of a name another registration holds, still uncommitted, waits for it and then
/// answers "username taken", as it would for an account being inserted (`PostgreSQL` and `MySQL`;
/// `SQLite` serializes writers). Without the claim first, `PostgreSQL` would not see the
/// uncommitted hold, and the second registration would create the account.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_concurrent_create_of_a_held_name_waits(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    let mut connections = independent_connections(&database, 2).await;
    let second = connections.pop().expect("second");
    let first = connections.pop().expect("first");
    let (first_stores, second_stores) = (
        stores_on(&world, &first).await,
        stores_on(&world, &second).await,
    );
    let (held, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let holding = tokio::spawn({
        let (held, release) = (held.clone(), release.clone());
        async move {
            let flows = &first_stores;
            let (username, email, password) = (
                UsernamePolicy::ASCII_4_TO_16
                    .parse("bobby")
                    .expect("username"),
                NormalizedEmail::parse("user1@example.com").expect("address"),
                hasher().hash_password("pw").await.expect("hash"),
            );
            with_transaction(&AuthConnection::new(&first), async |auth| {
                let new = NewRegistration {
                    username: &username,
                    email: &email,
                    password: &aster_forge_auth::accounts::test_support::new_password_hash(
                        password.clone(),
                    ),
                    standing: NewStanding::AwaitingActivation,
                    request: &REQUEST,
                };
                let Registration::AddressTaken(_notice) = flows.register_in(auth, new).await?
                else {
                    panic!("the address is taken");
                };
                held.notify_one();
                release.notified().await;
                Ok::<_, FlowError<HookFailed>>(())
            })
            .await
            .expect("the hold commits");
            first.close().await.expect("close");
        }
    });
    held.notified().await;
    let session = Session::of(&second).await.unwrap().expect("not SQLite");
    let mut task = tokio::spawn(async move {
        let answer = register(
            &second,
            &second_stores,
            "bobby",
            "bobby@example.com",
            NewStanding::AwaitingActivation,
        )
        .await;
        second.close().await.expect("close");
        answer
    });
    wait_for_lock_waiter(
        &world.db,
        &[session],
        &mut task,
        "the second registration waits",
    )
    .await;
    release.notify_one();
    holding.await.expect("holding");
    assert_eq!(
        task.await.expect("task"),
        Registered::UsernameTaken,
        "the held name answers \"username taken\""
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Eight registrations with the same taken address under different names, at once, all answer
/// alike, with no deadlock and no error (`PostgreSQL` and `MySQL`).
#[cfg(feature = "database-container-tests")]
pub(super) async fn registrations_with_one_taken_address_do_not_deadlock(backend: Backend) {
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "assumed", "active").await;
    let connections = independent_connections(&database, 8).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(connections.len()));
    let mut tasks = Vec::new();
    for (index, conn) in connections.into_iter().enumerate() {
        let stores = stores_on(&world, &conn).await;
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            let answer = register(
                &conn,
                &stores,
                &format!("probe{index}"),
                "user1@example.com",
                NewStanding::AwaitingActivation,
            )
            .await;
            conn.close().await.expect("close");
            answer
        }));
    }
    for task in tasks {
        assert_eq!(task.await.expect("no deadlock"), Registered::NameHeld);
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}
