//! An administrator's creation of an account (#709): the one way besides a registration and the
//! external sign-in, through the lifecycle, refused while password sign-in is off, the actor
//! judged under its lock, the creation audited.

use std::pin::Pin;

use aster_forge_auth::accounts::{AccountStatus, Created, EmailStanding, NewAccount};
use aster_forge_auth::flows::FlowError;
use aster_forge_auth::sessions::{Actor, SessionProof};

use super::admin::{admin_events, administer, sessions, sign_in};
use super::registration::{PASSWORD, find};
use super::reset::signs_in;
use super::*;

/// Every case, boxed where it is built, run after `contract` returned: a debug build keeps a stack
/// slot for each future a poll function builds, so `contract`'s frame (over 1 MiB) is the sum of
/// its cases', and the 2 MiB test stack has no room for these beneath it. The caller's frame
/// holds only this box.
pub(super) fn cases(backend: Backend) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        the_command_line_creates_an_assumed_account(backend).await;
        the_administrator_is_judged_and_audited(backend).await;
        password_sign_in_off_refuses_a_creation(backend).await;
        a_refused_creation_writes_no_account(backend).await;
    })
}

/// What a creation did, outside its transaction.
#[derive(Debug)]
enum Made {
    /// The new account, and whether the returned lock named it.
    New(Account, bool),
    UsernameTaken,
    EmailTaken,
    SignInAgain,
}

/// Creates `username` (`email`, password [`PASSWORD`]) as `actor`, in its own transaction.
async fn create(
    world: &World,
    flows: &AccountFlows<Hooks>,
    actor: &Actor<'_>,
    username: &str,
    email: &str,
    must_change_password: bool,
) -> Result<Made, FlowError<HookFailed>> {
    let username = UsernamePolicy::ASCII_4_TO_16
        .parse(username)
        .expect("username");
    let email = NormalizedEmail::parse(email).expect("address");
    let password = hasher().hash_password(PASSWORD).await.expect("hash");
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let new = NewAccount {
            username: &username,
            email: &email,
            password: &password,
            must_change_password,
        };
        Ok::<_, FlowError<HookFailed>>(
            match flows.create_account_in(auth, actor, new, &"admin").await? {
                Created::Held(created) => {
                    let locked = created.auth().account() == created.account().id();
                    Made::New(created.account().clone(), locked)
                }
                Created::UsernameTaken => Made::UsernameTaken,
                Created::EmailTaken(_) => Made::EmailTaken,
                Created::SignInAgain => Made::SignInAgain,
            },
        )
    })
    .await
}

/// The administrative audit entries (event, the audit row's user: the actor, else the account).
async fn admin_audits(world: &World) -> Vec<(AccountEvent, i64)> {
    world
        .audits()
        .await
        .into_iter()
        .filter(|(event, _, _)| {
            matches!(
                event,
                AccountEvent::Administered(_) | AccountEvent::AdministrationRefused(_)
            )
        })
        .map(|(event, user, _)| (event, user.get()))
        .collect()
}

/// The account rows, live or not, and the claimed names.
async fn rows(world: &World) -> (i64, i64) {
    let count = async |table: &str| -> i64 {
        world
            .db
            .query_one_raw(Statement::from_string(
                world.db.get_database_backend(),
                format!("SELECT COUNT(*) FROM {table}"),
            ))
            .await
            .expect("count")
            .expect("a row")
            .try_get_by_index::<i64>(0)
            .expect("count")
    };
    (
        count(ACCOUNTS_TABLE).await,
        count("aster_forge_auth_username_holds").await,
    )
}

/// The server's command line creates the first administrator: active, assumed (nobody proved
/// the address), its password set and a change of it due as asked, locked in the creating
/// transaction, recorded as the first account (setup stays closed) and audited with no actor.
async fn the_command_line_creates_an_assumed_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    assert!(
        !world.accounts.any_ever_in(&world.db).await.expect("read"),
        "a new instance"
    );
    let Made::New(carol, locked) = create(
        &world,
        &flows,
        &Actor::Offline,
        "carol",
        "carol@example.com",
        true,
    )
    .await
    .expect("created") else {
        panic!("carol is new");
    };
    assert!(locked, "the returned lock names the new account");
    assert_eq!(carol.status(), AccountStatus::Active);
    assert_eq!(carol.standing(), EmailStanding::Assumed);
    assert_eq!(carol.registration_expires_at(), None);
    assert!(carol.has_password());
    assert!(carol.must_change_password(), "a change is due, as asked");
    assert_eq!(
        find(&world, "carol").await,
        Some(carol.clone()),
        "committed"
    );
    assert!(
        world.accounts.any_ever_in(&world.db).await.expect("read"),
        "setup stays closed"
    );
    assert!(signs_in(&world, "carol", PASSWORD).await);
    // No actor: the test product's audit row names the account itself.
    assert_eq!(
        admin_audits(&world).await,
        [(
            AccountEvent::Administered(AdminAction::Create),
            carol.id().get()
        )]
    );
    let Made::New(dave, _) = create(
        &world,
        &flows,
        &Actor::Offline,
        "dave",
        "dave@example.com",
        false,
    )
    .await
    .expect("created") else {
        panic!("dave is new");
    };
    assert!(!dave.must_change_password(), "no change due");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A signed-in administrator creates an account, audited as the actor; once its sessions have
/// ended, it is asked to sign in again and nothing is written.
async fn the_administrator_is_judged_and_audited(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 9, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 9).await;
    let live = sessions.live(&token).await.expect("live").expect("live");
    let proof = SessionProof::new(&live).expect("a full session");
    let (flows, _worker) = world.flows();
    let Made::New(carol, _) = create(
        &world,
        &flows,
        &Actor::Session(&proof),
        "carol",
        "carol@example.com",
        false,
    )
    .await
    .expect("created") else {
        panic!("carol is new");
    };
    assert_eq!(
        admin_audits(&world).await,
        [(AccountEvent::Administered(AdminAction::Create), 9)],
        "the administrator is the actor"
    );
    // The administrator's sessions end: its proof no longer creates.
    let _ = administer(&world, &flows, 9, AdminChange::EndSessions).await;
    let before = rows(&world).await;
    let made = create(
        &world,
        &flows,
        &Actor::Session(&proof),
        "dave",
        "dave@example.com",
        false,
    )
    .await
    .expect("answered");
    assert!(matches!(made, Made::SignInAgain), "{made:?}");
    assert_eq!(
        rows(&world).await,
        before,
        "nothing written, no name claimed"
    );
    assert_eq!(find(&world, "dave").await, None);
    assert_eq!(
        admin_events(&world.audits().await),
        [
            AccountEvent::Administered(AdminAction::Create),
            AccountEvent::Administered(AdminAction::EndSessions),
        ],
        "only carol's creation and the sign-out"
    );
    assert!(
        find(&world, "carol")
            .await
            .is_some_and(|live| live == carol)
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// While password sign-in is off there is no local creation, as there is no registration:
/// refused before anything (no lock, no claim, no audit).
async fn password_sign_in_off_refuses_a_creation(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows_with(policy(PasswordSignIn::Disabled));
    let refused = create(
        &world,
        &flows,
        &Actor::Offline,
        "carol",
        "carol@example.com",
        false,
    )
    .await;
    assert!(matches!(refused, Err(FlowError::Disabled)), "{refused:?}");
    assert_eq!(rows(&world).await, (0, 0), "nothing written");
    assert_eq!(world.audits().await, []);
    assert!(!world.accounts.any_ever_in(&world.db).await.expect("read"));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A taken name or address answers so and writes nothing but the claim's placeholder: no
/// account, no audit. A failing audit rolls the whole creation back.
async fn a_refused_creation_writes_no_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 9, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let taken_name = create(
        &world,
        &flows,
        &Actor::Offline,
        "user9",
        "other@example.com",
        false,
    )
    .await
    .expect("answered");
    assert!(matches!(taken_name, Made::UsernameTaken), "{taken_name:?}");
    let taken_address = create(
        &world,
        &flows,
        &Actor::Offline,
        "carol",
        "user9@example.com",
        false,
    )
    .await
    .expect("answered");
    assert!(
        matches!(taken_address, Made::EmailTaken),
        "{taken_address:?}"
    );
    assert_eq!(find(&world, "carol").await, None);
    assert_eq!(rows(&world).await.0, 1, "user9 only");
    world.hooks.0.failing_audits.store(1, Ordering::SeqCst);
    let failed = create(
        &world,
        &flows,
        &Actor::Offline,
        "dave",
        "dave@example.com",
        false,
    )
    .await;
    assert!(matches!(failed, Err(FlowError::Hook(_))), "{failed:?}");
    assert_eq!(
        find(&world, "dave").await,
        None,
        "rolled back with its audit"
    );
    assert_eq!(admin_audits(&world).await, []);
    world.db.close().await.expect("close");
    database.cleanup().await;
}
