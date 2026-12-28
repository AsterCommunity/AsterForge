//! Administrative batches (47, 2026-12-10): all or nothing, in the canonical order, and two
//! renames to one name at once.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_auth::accounts::lifecycle::OtherWaysIn;
use aster_forge_auth::accounts::{AccountStatus, EmailStanding};
use aster_forge_auth::flows::{AdminOutcome, FlowError};
use aster_forge_auth::sessions::{Actor, AdminLock, Recency};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::UsernamePolicy;

use super::admin::{admin_events, administer, find_account, temporary_password};
use super::*;

/// A batch that writes a notice arms the transaction's wake, so its commit wakes the outbox
/// consumer; a batch that mails nothing wakes nobody (#1010).
pub(super) async fn a_batch_wakes_the_outbox_only_for_a_notice(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "proven", "active").await;
    let hash = temporary_password(&world).await;
    let (flows, _worker) = world.flows();
    let mut consumer = world.mail_wakeup.observe();
    let temporary = AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep);
    assert_eq!(
        administer(&world, &flows, 1, temporary).await,
        (AdminOutcome::Done, true)
    );
    assert!(
        consumer.take(),
        "the notice's committed transaction woke the outbox consumer"
    );
    let waive = AdminChange::PasswordChange(PasswordChangeDue::Waived);
    assert_eq!(
        administer(&world, &flows, 1, waive).await,
        (AdminOutcome::Done, false)
    );
    assert!(!consumer.take(), "a batch that mails nothing wakes nobody");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Runs `changes` on `target` from the command line, in its own transaction: the batch's outcome
/// and what it wrote.
pub(super) async fn run(
    world: &World,
    flows: &AccountFlows<Hooks>,
    target: i64,
    changes: &[AdminChange<'_>],
) -> Result<(AdminOutcome, Vec<AdminAction>), FlowError<HookFailed>> {
    let accounts = world.accounts.clone();
    with_transaction_effects(
        &AuthConnection::new(&world.db),
        world.wake(),
        async |auth, wake| {
            let AdminLock::Held(held) = accounts
                .lock_for_admin(auth, &Actor::Offline, AccountId::new(target), Recency::Any)
                .await
                .map_err(FlowError::Accounts)?
            else {
                panic!("live");
            };
            let done = flows.administer_in(held, changes, &"admin", wake).await?;
            Ok((done.outcome(), done.done().to_vec()))
        },
    )
    .await
}

/// Changes given in any order are applied in the canonical one (an activation before a rename,
/// so an account awaiting activation can be activated and renamed at once), and the version
/// moves once for a batch.
pub(super) async fn a_batch_is_applied_in_order(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    super::registration::registered(&world, "alice").await;
    seed(&world.db, 15, "proven", "active").await;
    let alice = super::registration::find(&world, "alice")
        .await
        .expect("alice")
        .id()
        .get();
    let name = |text: &str| UsernamePolicy::ASCII_4_TO_16.parse(text).expect("name");
    let hash = temporary_password(&world).await;
    let (flows, _worker) = world.flows();
    // Given out of order: rename, then activate; applied activation first.
    let renamed = name("alicia");
    assert_eq!(
        run(
            &world,
            &flows,
            alice,
            &[AdminChange::Rename(&renamed), AdminChange::Activate]
        )
        .await
        .expect("batch"),
        (
            AdminOutcome::Done,
            vec![AdminAction::Activate, AdminAction::Rename]
        )
    );
    let account = find_account(&world, alice).await;
    assert_eq!(account.username(), "alicia");
    assert_eq!(account.standing(), EmailStanding::Assumed);
    assert_eq!(
        account.session_version().value(),
        1,
        "neither ends sessions"
    );
    // Three changes that end sessions: the version moves once.
    assert_eq!(
        run(
            &world,
            &flows,
            15,
            &[
                AdminChange::EndSessions,
                AdminChange::PasswordChange(PasswordChangeDue::Required),
                AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep),
            ]
        )
        .await
        .expect("batch")
        .0,
        AdminOutcome::Done
    );
    assert_eq!(find_account(&world, 15).await.session_version().value(), 2);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A batch whose last change is refused (by the product, or a taken name) writes nothing but the
/// refusal; one naming a change twice, disabling with a temporary password, or deciding the
/// standing twice (a prove or an unprove beside an activation or an address move), is refused
/// before the product is asked.
pub(super) async fn a_refused_batch_writes_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 15, "proven", "active").await;
    seed(&world.db, 16, "proven", "active").await;
    let name = |text: &str| UsernamePolicy::ASCII_4_TO_16.parse(text).expect("name");
    let renamed = name("user16");
    let (flows, _worker) = world.flows();
    let before = find_account(&world, 15).await;
    let audits = world.audits().await.len();
    // The last change refused by the product: nothing written but the refusal.
    world.hooks.0.refuse_rename.store(true, Ordering::SeqCst);
    let other = name("zorro");
    assert_eq!(
        run(
            &world,
            &flows,
            15,
            &[
                AdminChange::Status(AccountStatus::Disabled),
                AdminChange::EndSessions,
                AdminChange::Rename(&other),
            ]
        )
        .await
        .expect("batch")
        .0,
        AdminOutcome::Refused
    );
    world.hooks.0.refuse_rename.store(false, Ordering::SeqCst);
    assert_eq!(find_account(&world, 15).await, before, "nothing written");
    let audits_now = world.audits().await;
    assert_eq!(
        admin_events(&audits_now[audits..]),
        [AccountEvent::AdministrationRefused(AdminAction::Rename)]
    );
    // A name another account has, last in a batch: nothing written.
    assert_eq!(
        run(
            &world,
            &flows,
            15,
            &[AdminChange::EndSessions, AdminChange::Rename(&renamed)]
        )
        .await
        .expect("batch")
        .0,
        AdminOutcome::UsernameTaken
    );
    assert_eq!(find_account(&world, 15).await, before, "nothing written");
    // Conflicting batches are refused before anything.
    conflicting_batches_are_refused_before_the_product_is_asked(&world, &flows, 15).await;
    assert_eq!(find_account(&world, 15).await, before, "nothing written");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The conflicting batches, each refused before the product is asked, nothing written: one kind
/// twice, a temporary password with a disabling, and two decisions of one standing in one batch.
async fn conflicting_batches_are_refused_before_the_product_is_asked(
    world: &World,
    flows: &AccountFlows<Hooks>,
    target: i64,
) {
    let renamed = UsernamePolicy::ASCII_4_TO_16.parse("zorro").expect("name");
    let second = UsernamePolicy::ASCII_4_TO_16.parse("alpha").expect("name");
    let moved = NormalizedEmail::parse("moved@example.test").expect("an address");
    let hash = temporary_password(world).await;
    let before = find_account(world, target).await;
    for (changes, why) in [
        (
            vec![AdminChange::EndSessions, AdminChange::EndSessions],
            "the same change twice",
        ),
        (
            vec![
                AdminChange::Status(AccountStatus::Disabled),
                AdminChange::Status(AccountStatus::Active),
            ],
            "two statuses",
        ),
        (
            vec![AdminChange::Rename(&renamed), AdminChange::Rename(&second)],
            "two renames",
        ),
        (
            vec![
                AdminChange::PasswordChange(PasswordChangeDue::Required),
                AdminChange::PasswordChange(PasswordChangeDue::Waived),
            ],
            "a password change both required and waived",
        ),
        (
            vec![
                AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep),
                AdminChange::Status(AccountStatus::Disabled),
            ],
            "disabling with a temporary password",
        ),
        (
            vec![AdminChange::Prove, AdminChange::Activate],
            "a prove beside an activation",
        ),
        (
            vec![AdminChange::Prove, AdminChange::Email(&moved)],
            "a prove beside an address move",
        ),
        (
            vec![AdminChange::Unprove, AdminChange::Activate],
            "an unprove beside an activation",
        ),
        (
            vec![AdminChange::Unprove, AdminChange::Email(&moved)],
            "an unprove beside an address move",
        ),
        (
            vec![AdminChange::Prove, AdminChange::Unprove],
            "a prove and an unprove",
        ),
    ] {
        let asked = world.hooks.0.admin_asked.lock().expect("asked").len();
        assert!(
            matches!(
                run(world, flows, target, &changes).await,
                Err(FlowError::ConflictingChanges)
            ),
            "{why}"
        );
        assert_eq!(
            world.hooks.0.admin_asked.lock().expect("asked").len(),
            asked,
            "{why}: the product was not asked"
        );
    }
    assert_eq!(find_account(world, target).await, before, "nothing written");
}

/// The checks read the account as the batch's earlier changes leave it: a disabled account
/// enabled in the same batch takes a temporary password.
pub(super) async fn the_checks_read_the_batch_so_far(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 17, "proven", "disabled").await;
    let hash = temporary_password(&world).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        run(
            &world,
            &flows,
            17,
            &[
                AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep),
                AdminChange::Status(AccountStatus::Active),
            ]
        )
        .await
        .expect("batch"),
        (
            AdminOutcome::Done,
            vec![AdminAction::Enable, AdminAction::TemporaryPassword]
        )
    );
    let account = find_account(&world, 17).await;
    assert_eq!(account.status(), AccountStatus::Active);
    assert!(account.must_change_password());
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Two renames to one free name at once (`PostgreSQL` and `MySQL`): the second waits for the
/// first's claim, then answers "taken" from the committed row (a locking read), never a database
/// error from a stale snapshot.
#[cfg(feature = "database-container-tests")]
pub(super) async fn concurrent_renames_to_one_name_answer_taken(backend: Backend) {
    use aster_forge_auth::accounts::AccountStore;
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 13, "proven", "active").await;
    seed(&world.db, 14, "proven", "active").await;
    let mut connections = independent_connections(&database, 2).await;
    let second = connections.pop().expect("second");
    let first = connections.pop().expect("first");
    let flows_on = async |conn: &DatabaseConnection| {
        let ready = ready_on(conn, &world.clock).await;
        let accounts = AccountStore::connect(&ready, ()).expect("accounts");
        let (flows, _worker) = AccountFlows::new(
            flow_stores(&ready, conn, &world.second_factors),
            world.credentials.clone(),
            world.hooks.clone(),
            policy(PasswordSignIn::Enabled),
            world.mail_wakeup.clone(),
            world.tasks.clone(),
        );
        (accounts, flows)
    };
    let first_stores = flows_on(&first).await;
    let second_stores = flows_on(&second).await;
    let (held, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let first_wake = world.wake();
    let second_wake = world.wake();
    let holding = tokio::spawn({
        let (held, release) = (held.clone(), release.clone());
        async move {
            let (accounts, flows) = &first_stores;
            let name = UsernamePolicy::ASCII_4_TO_16.parse("zelda").expect("name");
            let outcome = with_transaction_effects(
                &AuthConnection::new(&first),
                first_wake,
                async |auth, wake| {
                    let AdminLock::Held(locked) = accounts
                        .lock_for_admin(auth, &Actor::Offline, AccountId::new(13), Recency::Any)
                        .await
                        .map_err(FlowError::Accounts)?
                    else {
                        panic!("live");
                    };
                    let done = flows
                        .administer_in(locked, &[AdminChange::Rename(&name)], &"admin", wake)
                        .await?;
                    held.notify_one();
                    release.notified().await;
                    Ok::<_, FlowError<HookFailed>>(done.outcome())
                },
            )
            .await
            .expect("the first rename");
            first.close().await.expect("close");
            outcome
        }
    });
    held.notified().await;
    let session = Session::of(&second).await.unwrap().expect("not SQLite");
    let mut task = tokio::spawn(async move {
        let (accounts, flows) = &second_stores;
        let name = UsernamePolicy::ASCII_4_TO_16.parse("zelda").expect("name");
        let outcome = with_transaction_effects(
            &AuthConnection::new(&second),
            second_wake,
            async |auth, wake| {
                let AdminLock::Held(locked) = accounts
                    .lock_for_admin(auth, &Actor::Offline, AccountId::new(14), Recency::Any)
                    .await
                    .map_err(FlowError::Accounts)?
                else {
                    panic!("live");
                };
                let done = flows
                    .administer_in(locked, &[AdminChange::Rename(&name)], &"admin", wake)
                    .await?;
                Ok::<_, FlowError<HookFailed>>(done.outcome())
            },
        )
        .await;
        second.close().await.expect("close");
        outcome
    });
    wait_for_lock_waiter(&world.db, &[session], &mut task, "the second rename waits").await;
    release.notify_one();
    assert_eq!(holding.await.expect("first"), AdminOutcome::Done);
    assert_eq!(
        task.await
            .expect("second")
            .expect("an answer, not an error"),
        AdminOutcome::UsernameTaken
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
