//! An administrator's creation of an account (#709): the one way besides a registration and the
//! external sign-in, through the lifecycle, refused while password sign-in is off, the actor
//! judged under its lock, the creation audited.

use aster_forge_auth::accounts::{AccountStatus, Created, EmailStanding, NewAccount};
use aster_forge_auth::flows::{AdminOutcome, FlowError};
use aster_forge_auth::sessions::{Actor, Recency, SessionProof};

use super::admin::{administer, sessions, sign_in};
use super::registration::{PASSWORD, find};
use super::reset::signs_in;
use super::*;

/// What a creation did, outside its transaction.
#[derive(Debug)]
enum Made {
    /// The new account, and whether the returned lock named it.
    New(Account, bool),
    UsernameTaken,
    EmailTaken,
    SignInAgain,
    Refused,
}

/// The creation's password-change due flag and initial status.
#[derive(Clone, Copy)]
struct Creation {
    due: PasswordChangeDue,
    status: AccountStatus,
}

/// Creates `username` (`email`, password [`PASSWORD`]) as `actor`, in its own transaction.
async fn create(
    world: &World,
    flows: &AccountFlows<Hooks>,
    actor: &Actor<'_>,
    recency: Recency,
    username: &str,
    email: &str,
    due: PasswordChangeDue,
) -> Result<Made, FlowError<HookFailed>> {
    create_as(
        world,
        flows,
        actor,
        recency,
        username,
        email,
        Creation {
            due,
            status: AccountStatus::Active,
        },
    )
    .await
}

/// Creates `username` (`email`, password [`PASSWORD`]) as `actor` with `creation`'s due flag
/// and initial status, in its own transaction.
async fn create_as(
    world: &World,
    flows: &AccountFlows<Hooks>,
    actor: &Actor<'_>,
    recency: Recency,
    username: &str,
    email: &str,
    creation: Creation,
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
            password: &aster_forge_auth::accounts::test_support::new_password_hash(
                password.clone(),
            ),
            must_change_password: creation.due == PasswordChangeDue::Required,
            status: creation.status,
        };
        Ok::<_, FlowError<HookFailed>>(
            match flows
                .create_account_in(auth, actor, new, recency, &"admin")
                .await?
            {
                Created::Held(created) => {
                    let locked = created.auth().account() == created.account().id();
                    Made::New(created.account().clone(), locked)
                }
                Created::UsernameTaken => Made::UsernameTaken,
                Created::EmailTaken(_) => Made::EmailTaken,
                Created::SignInAgain => Made::SignInAgain,
                Created::Refused => Made::Refused,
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
pub(super) async fn the_command_line_creates_an_assumed_account(backend: Backend) {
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
        Recency::Any,
        "carol",
        "carol@example.com",
        PasswordChangeDue::Required,
    )
    .await
    .expect("created") else {
        panic!("carol is new");
    };
    assert!(locked, "the returned lock names the new account");
    assert_eq!(
        *world.hooks.0.admin_asked.lock().expect("asked"),
        [(AdminActor::Offline, AdminAction::Create)],
        "the command line's creation asks the product too"
    );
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
        Recency::Any,
        "dave",
        "dave@example.com",
        PasswordChangeDue::Waived,
    )
    .await
    .expect("created") else {
        panic!("dave is new");
    };
    assert!(!dave.must_change_password(), "no change due");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The command line creates a disabled account in its one creation transaction: it comes back
/// disabled and cannot sign in. A second creation with its username or address writes nothing.
pub(super) async fn the_command_line_creates_a_disabled_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let Made::New(carol, locked) = create_as(
        &world,
        &flows,
        &Actor::Offline,
        Recency::Any,
        "carol",
        "carol@example.com",
        Creation {
            due: PasswordChangeDue::Waived,
            status: AccountStatus::Disabled,
        },
    )
    .await
    .expect("created") else {
        panic!("carol is new");
    };
    assert!(locked, "the returned lock names the new account");
    assert_eq!(carol.status(), AccountStatus::Disabled);
    assert_eq!(carol.standing(), EmailStanding::Assumed);
    assert!(carol.has_password());
    assert!(!carol.may_sign_in(), "a disabled account may not sign in");
    assert_eq!(
        find(&world, "carol").await,
        Some(carol.clone()),
        "committed as disabled"
    );
    assert!(
        !signs_in(&world, "carol", PASSWORD).await,
        "password sign-in refuses a disabled account"
    );
    let taken_name = create_as(
        &world,
        &flows,
        &Actor::Offline,
        Recency::Any,
        "carol",
        "other@example.com",
        Creation {
            due: PasswordChangeDue::Waived,
            status: AccountStatus::Disabled,
        },
    )
    .await
    .expect("answered");
    assert!(matches!(taken_name, Made::UsernameTaken), "{taken_name:?}");
    let taken_address = create_as(
        &world,
        &flows,
        &Actor::Offline,
        Recency::Any,
        "dave",
        "carol@example.com",
        Creation {
            due: PasswordChangeDue::Waived,
            status: AccountStatus::Disabled,
        },
    )
    .await
    .expect("answered");
    assert!(
        matches!(taken_address, Made::EmailTaken),
        "{taken_address:?}"
    );
    assert_eq!(rows(&world).await.0, 1, "carol only");
    assert_eq!(find(&world, "dave").await, None);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A signed-in administrator creates an account, audited as the actor; once its sessions have
/// ended, it is asked to sign in again and nothing is written.
pub(super) async fn the_administrator_is_judged_and_audited(backend: Backend) {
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
        Recency::Any,
        "carol",
        "carol@example.com",
        PasswordChangeDue::Waived,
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
    assert_eq!(
        administer(&world, &flows, 9, AdminChange::EndSessions)
            .await
            .0,
        AdminOutcome::Done
    );
    let before = rows(&world).await;
    let made = create(
        &world,
        &flows,
        &Actor::Session(&proof),
        Recency::Any,
        "dave",
        "dave@example.com",
        PasswordChangeDue::Waived,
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
        admin_audits(&world)
            .await
            .into_iter()
            .map(|(event, _)| event)
            .collect::<Vec<_>>(),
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

/// The product chooses how recent the administrator's sign-in must be, as for its other changes
/// (`lock_for_admin`): a fresh session creates with `Recent`; an hour later the same session is
/// asked to sign in again with `Recent`, nothing written (no row, no claim, no audit), and still
/// creates with `Any`.
pub(super) async fn the_product_chooses_the_recency_of_the_sign_in(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 9, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 9).await;
    let live = sessions.live(&token).await.expect("live").expect("live");
    let proof = SessionProof::new(&live).expect("a full session");
    let (flows, _worker) = world.flows();
    let by = Actor::Session(&proof);
    let fresh = create(
        &world,
        &flows,
        &by,
        Recency::Recent,
        "carol",
        "carol@example.com",
        PasswordChangeDue::Waived,
    )
    .await
    .expect("created");
    assert!(matches!(fresh, Made::New(..)), "{fresh:?}");
    world.clock.set(at(T0 + 3_600));
    let before = (rows(&world).await, admin_audits(&world).await);
    let stale = create(
        &world,
        &flows,
        &by,
        Recency::Recent,
        "dave",
        "dave@example.com",
        PasswordChangeDue::Waived,
    )
    .await
    .expect("answered");
    assert!(matches!(stale, Made::SignInAgain), "{stale:?}");
    assert_eq!(
        (rows(&world).await, admin_audits(&world).await),
        before,
        "nothing written: no row, no claim, no audit"
    );
    assert_eq!(find(&world, "dave").await, None);
    let any = create(
        &world,
        &flows,
        &by,
        Recency::Any,
        "dave",
        "dave@example.com",
        PasswordChangeDue::Waived,
    )
    .await
    .expect("created");
    assert!(matches!(any, Made::New(..)), "{any:?}");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The product's one administrator hook decides a creation (#721), under the actor's lock and
/// before the name is claimed: asked with the actor; a refusal is `Refused`, audited as a refused
/// creation naming the username it asked for, with no account id, and nothing else is written
/// (no account, no claim).
pub(super) async fn the_product_decides_who_may_create(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 9, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 9).await;
    let live = sessions.live(&token).await.expect("live").expect("live");
    let proof = SessionProof::new(&live).expect("a full session");
    let (flows, _worker) = world.flows();
    world.hooks.0.refuse_admin.store(true, Ordering::SeqCst);
    let before = rows(&world).await;
    let refused = create(
        &world,
        &flows,
        &Actor::Session(&proof),
        Recency::Any,
        "carol",
        "carol@example.com",
        PasswordChangeDue::Waived,
    )
    .await
    .expect("answered");
    assert!(matches!(refused, Made::Refused), "{refused:?}");
    assert_eq!(rows(&world).await, before, "no account, no claim");
    assert_eq!(find(&world, "carol").await, None);
    assert_eq!(
        *world.hooks.0.admin_asked.lock().expect("asked"),
        [(AdminActor::Account(AccountId::new(9)), AdminAction::Create)],
        "asked once, with the actor"
    );
    assert_eq!(
        admin_audits(&world).await,
        [(AccountEvent::AdministrationRefused(AdminAction::Create), 9)]
    );
    // The command line is refused alike: audited with no actor and no account id.
    let offline = create(
        &world,
        &flows,
        &Actor::Offline,
        Recency::Any,
        "dave",
        "dave@example.com",
        PasswordChangeDue::Waived,
    )
    .await
    .expect("answered");
    assert!(matches!(offline, Made::Refused), "{offline:?}");
    assert_eq!(
        admin_audits(&world).await,
        [
            (AccountEvent::AdministrationRefused(AdminAction::Create), 9),
            (AccountEvent::AdministrationRefused(AdminAction::Create), 0),
        ],
        "the audit row's user: the actor, else none (0)"
    );
    assert_eq!(
        refused_entities(&world).await,
        [
            (None, Some("carol".to_owned())),
            (None, Some("dave".to_owned())),
        ],
        "named by the username asked for, no account id"
    );
    world.hooks.0.refuse_admin.store(false, Ordering::SeqCst);
    let made = create(
        &world,
        &flows,
        &Actor::Session(&proof),
        Recency::Any,
        "carol",
        "carol@example.com",
        PasswordChangeDue::Waived,
    )
    .await
    .expect("created");
    assert!(matches!(made, Made::New(..)), "{made:?}");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The entities of the refused creations' audit rows, in order: their ids and names.
async fn refused_entities(world: &World) -> Vec<(Option<i64>, Option<String>)> {
    world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!(
                "SELECT entity_id, entity_name FROM aster_forge_audit_logs WHERE action = '{}' \
                 ORDER BY id",
                AccountEvent::AdministrationRefused(AdminAction::Create).as_str()
            ),
        ))
        .await
        .expect("query")
        .into_iter()
        .map(|row| {
            (
                row.try_get_by_index::<Option<i64>>(0).expect("entity id"),
                row.try_get_by_index::<Option<String>>(1)
                    .expect("entity name"),
            )
        })
        .collect()
}

/// While password sign-in is off there is no local creation, as there is no registration:
/// refused before anything (no lock, no claim, no audit).
pub(super) async fn password_sign_in_off_refuses_a_creation(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows_with(policy(PasswordSignIn::Disabled));
    let refused = create(
        &world,
        &flows,
        &Actor::Offline,
        Recency::Any,
        "carol",
        "carol@example.com",
        PasswordChangeDue::Waived,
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
pub(super) async fn a_refused_creation_writes_no_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 9, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let taken_name = create(
        &world,
        &flows,
        &Actor::Offline,
        Recency::Any,
        "user9",
        "other@example.com",
        PasswordChangeDue::Waived,
    )
    .await
    .expect("answered");
    assert!(matches!(taken_name, Made::UsernameTaken), "{taken_name:?}");
    let taken_address = create(
        &world,
        &flows,
        &Actor::Offline,
        Recency::Any,
        "carol",
        "user9@example.com",
        PasswordChangeDue::Waived,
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
        Recency::Any,
        "dave",
        "dave@example.com",
        PasswordChangeDue::Waived,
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

/// An administrator creating an account with its own name while the upkeep releases that name's
/// expired hold (`PostgreSQL` and `MySQL`): the creation holds the administrator's account and
/// waits for the hold, the release holds the hold and waits for the account. The database breaks
/// the cycle, and the side it picks fails with a retryable error: the creation answers "taken" or
/// fails retryably, and the hold is released by this run (its release retries) or, if this run
/// skipped or lost it, by the next one. The administrator keeps the account and its name.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_creation_meeting_the_release_of_its_name_is_retryable(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    use super::admin::find_account;
    use super::unactivated::{limit, seed_hold};

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 9, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 9).await;
    let live = sessions.live(&token).await.expect("live").expect("live");
    let proof = SessionProof::new(&live).expect("a full session");
    // user9's own registration still holds its name, past the hold's end: the upkeep's next
    // candidate.
    seed_hold(&world, "user9", at(T0 + 60)).await;
    world.clock.set(at(T0 + 120));
    let mut connections = independent_connections(&database, 3).await;
    let removal_db = connections.pop().expect("removal");
    let creation_db = connections.pop().expect("creation");
    let holder = connections.pop().expect("holder");
    // The administrator's session row, held: the creation stops after it locked the account.
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(
            "UPDATE aster_forge_auth_sessions SET account_id = account_id \
             WHERE account_id = 9",
        )
        .await
        .expect("hold the session row");

    let (creating, _creating_worker) = flows_on(&world, &creation_db).await;
    let (removing, _removing_worker) = flows_on(&world, &removal_db).await;
    let creation_session = Session::of(&creation_db)
        .await
        .unwrap()
        .expect("not SQLite");
    let mut creation = tokio::spawn(create_on(
        creating,
        creation_db.clone(),
        proof,
        "user9",
        "other@example.com",
    ));
    wait_for_lock_waiter(
        &world.db,
        &[creation_session],
        &mut creation,
        "the creation waits for the session row, the account locked",
    )
    .await;
    let removal_session = Session::of(&removal_db).await.unwrap().expect("not SQLite");
    let mut removal = tokio::spawn(async move { removing.delete_unactivated(limit()).await });
    wait_for_lock_waiter(
        &world.db,
        &[removal_session],
        &mut removal,
        "the release holds the hold and waits for the account",
    )
    .await;
    // The creation goes on to claim the name, whose hold the release holds: a cycle.
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    let created = creation.await.expect("task");
    assert!(
        matches!(created, Ok("username taken") | Err(true)),
        "taken, or a retryable error: {created:?}"
    );
    let removed = removal.await.expect("task");
    assert!(
        removed
            .as_ref()
            .map_or_else(|error| error.is_retryable(|_| false), |_| true),
        "the run ends well, or retryably: {removed:?}"
    );
    let (flows, _worker) = world.flows();
    let again = flows.delete_unactivated(limit()).await.expect("upkeep");
    let first = removed.map_or(0, |removed| removed.holds);
    assert!(
        matches!((first, again.holds), (1, 0) | (0, 1)),
        "released once, by this run or the next: {first}, {again:?}"
    );
    assert!(!held(&world, "user9").await, "the hold is gone");
    let user9 = find_account(&world, 9).await;
    assert_eq!(
        user9.username(),
        "user9",
        "the administrator keeps its name"
    );
    holder.close().await.expect("close");
    creation_db.close().await.expect("close");
    removal_db.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An administrator creating an account with an address a lower id has, while another
/// administrative transaction locks that lower id and then the administrator (`lock_for_admin`,
/// ascending ids; `PostgreSQL` and `MySQL`): the creation holds the administrator's account and,
/// its insert refused, reads the address's owner with a shared lock, which the other holds; the
/// other waits for the administrator's account. The database breaks the cycle: exactly one side
/// fails, with a retryable error, and the other gets its answer.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_creation_meeting_an_administrators_lock_is_retryable(backend: Backend) {
    use aster_forge_auth::accounts::AccountStoreError;
    use aster_forge_auth::sessions::AdminLock;
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 5, "proven", "active").await;
    seed(&world.db, 9, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 9).await;
    let live = sessions.live(&token).await.expect("live").expect("live");
    let proof = SessionProof::new(&live).expect("a full session");
    let mut connections = independent_connections(&database, 3).await;
    let admin_db = connections.pop().expect("administration");
    let creation_db = connections.pop().expect("creation");
    let holder = connections.pop().expect("holder");
    // The administrator's session row, held: the creation stops after it locked the account.
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(
            "UPDATE aster_forge_auth_sessions SET account_id = account_id \
             WHERE account_id = 9",
        )
        .await
        .expect("hold the session row");
    let (creating, _creating_worker) = flows_on(&world, &creation_db).await;
    let creation_session = Session::of(&creation_db)
        .await
        .unwrap()
        .expect("not SQLite");
    let mut creation = tokio::spawn(create_on(
        creating,
        creation_db.clone(),
        proof.clone(),
        "carol",
        "user5@example.com",
    ));
    wait_for_lock_waiter(
        &world.db,
        &[creation_session],
        &mut creation,
        "the creation waits for the session row, the account locked",
    )
    .await;
    // The administrator acts on user5: user5's lock, then its own.
    let accounts = world.accounts.clone();
    let admin_session = Session::of(&admin_db).await.unwrap().expect("not SQLite");
    let mut locking = tokio::spawn({
        let admin_db = admin_db.clone();
        async move {
            let by = Actor::Session(&proof);
            with_transaction(&AuthConnection::new(&admin_db), async |auth| {
                Ok::<_, AccountStoreError>(
                    match accounts
                        .lock_for_admin(auth, &by, AccountId::new(5), Recency::Any)
                        .await?
                    {
                        AdminLock::Held(_) => "held",
                        AdminLock::SignInAgain | AdminLock::NotFound => "answered otherwise",
                    },
                )
            })
            .await
            .map_err(|error| error.is_retryable())
        }
    });
    wait_for_lock_waiter(
        &world.db,
        &[admin_session],
        &mut locking,
        "the other transaction holds user5 and waits for the administrator",
    )
    .await;
    // The creation goes on: its insert is refused, and it reads user5 with a shared lock.
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    let created = creation.await.expect("task");
    let locked = locking.await.expect("task");
    assert!(
        matches!(
            (created, locked),
            (Err(true), Ok("held")) | (Ok("email taken"), Err(true))
        ),
        "exactly one side fails, retryably: {created:?}, {locked:?}"
    );
    assert_eq!(find(&world, "carol").await, None, "nothing was created");
    holder.close().await.expect("close");
    creation_db.close().await.expect("close");
    admin_db.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The account flows of the world on `db`, a connection of their own.
#[cfg(feature = "database-container-tests")]
async fn flows_on(
    world: &World,
    db: &DatabaseConnection,
) -> (AccountFlows<Hooks>, DeferredMailWorker<Hooks>) {
    let ready = ready_on(db, &world.clock).await;
    AccountFlows::new(
        flow_stores(&ready, db, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
    )
}

/// The account signed in as `proof` creates `username` with `email` on `db`, in its own
/// transaction: the answer's name, or whether the error is retryable.
#[cfg(feature = "database-container-tests")]
async fn create_on(
    flows: AccountFlows<Hooks>,
    db: DatabaseConnection,
    proof: SessionProof,
    username: &'static str,
    email: &'static str,
) -> Result<&'static str, bool> {
    let username = UsernamePolicy::ASCII_4_TO_16
        .parse(username)
        .expect("username");
    let email = NormalizedEmail::parse(email).expect("address");
    let password = hasher().hash_password(PASSWORD).await.expect("hash");
    let by = Actor::Session(&proof);
    with_transaction(&AuthConnection::new(&db), async |auth| {
        let new = NewAccount {
            username: &username,
            email: &email,
            password: &aster_forge_auth::accounts::test_support::new_password_hash(
                password.clone(),
            ),
            must_change_password: false,
            status: aster_forge_auth::accounts::AccountStatus::Active,
        };
        Ok::<_, FlowError<HookFailed>>(
            match flows
                .create_account_in(auth, &by, new, Recency::Any, &"admin")
                .await?
            {
                Created::Held(_) => "created",
                Created::UsernameTaken => "username taken",
                Created::EmailTaken(_) => "email taken",
                Created::SignInAgain => "sign in again",
                Created::Refused => "refused",
            },
        )
    })
    .await
    .map_err(|error| error.is_retryable(|_| false))
}

/// Whether a hold (not a claim's placeholder) is on `name`.
#[cfg(feature = "database-container-tests")]
async fn held(world: &World, name: &str) -> bool {
    let backend = world.db.get_database_backend();
    let (first, second) = if backend == DatabaseBackend::Postgres {
        ("$1", "$2")
    } else {
        ("?", "?")
    };
    !world
        .db
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "SELECT username FROM aster_forge_auth_username_holds WHERE username = {first} \
                 AND held_until > {second}"
            ),
            [name.into(), at(0).into()],
        ))
        .await
        .expect("query")
        .is_empty()
}
