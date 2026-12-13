//! Accounts that never activated are removed one registration window (an hour here) after their
//! registration, with their name's hold, in the run that frees the names of registrations with a
//! taken address, in one order, so a free address and a taken one look the same afterwards too
//! (47, 2026-12-09). An account existed once for good, whatever the removal deletes.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use std::num::NonZeroU32;

use aster_forge_auth::accounts::test_support::create_account;
use aster_forge_auth::accounts::{Created, NewAccount};
use aster_forge_auth::credentials::PasswordHash;
use aster_forge_auth::flows::{Activation, Removed};
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_validation::email::NormalizedEmail;

use super::activation::confirm;
use super::registration::{
    Answer, PASSWORD, Product, answer, find, mails_of, register_as, registered,
};
use super::*;

/// The username hold table.
const HOLDS: &str = "aster_forge_auth_username_holds";

pub(super) fn limit() -> NonZeroU32 {
    NonZeroU32::new(100).expect("limit")
}

/// After the window: an account still awaiting activation is removed (the product's rows through
/// its hook first), with the expired hold of a name tried with a taken address, in one run; a
/// fresh one, an activated one and one the product keeps stay. The name and the address then
/// register again, and the probe "wait out the window, register the name again" answers the
/// same for a free address and a taken one.
pub(super) async fn an_unactivated_account_is_removed_after_its_window(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    for name in ["alice", "bobby", "dave"] {
        registered(&world, name).await;
    }
    assert_eq!(
        answer(&world, "erin", "alice@example.com").await,
        Answer::CheckYourMail,
        "erin is held: alice's address is taken"
    );
    let dave = find(&world, "dave").await.expect("dave").id();
    world.hooks.0.keep.lock().expect("keep").insert(dave);
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET email_standing = 'proven', email_proven_at = created_at \
             WHERE username = 'bobby'"
        ))
        .await
        .expect("bobby activated");
    world.clock.set(at(T0 + 1800));
    registered(&world, "carol").await;
    let alice = find(&world, "alice").await.expect("alice").id();
    let (flows, _worker) = world.flows();

    world.clock.set(at(T0 + 3599));
    assert_eq!(
        flows.delete_unactivated(limit()).await.expect("upkeep"),
        Removed::default(),
        "a second before the window ends: no hold, no account (registrations leave no placeholder)"
    );
    world.clock.set(at(T0 + 3600));
    assert_eq!(
        flows.delete_unactivated(limit()).await.expect("upkeep"),
        Removed {
            holds: 2,
            accounts: 1,
            placeholders: 0,
            kept: 1,
            skipped: 0,
        },
        "erin's and bobby's holds (bobby keeps his name: activated), alice with hers; dave kept"
    );
    assert!(find(&world, "alice").await.is_none(), "alice is removed");
    assert_eq!(
        *world.hooks.0.removed.lock().expect("removed"),
        [alice],
        "through the product's hook"
    );
    for (name, why) in [
        ("bobby", "activated"),
        ("carol", "fresh"),
        ("dave", "kept by the product"),
    ] {
        assert!(find(&world, name).await.is_some(), "{name}: {why}");
    }
    // Both names and alice's address are free again, alike.
    assert_eq!(
        answer(&world, "alice", "alice@example.com").await,
        Answer::CheckYourMail
    );
    assert_eq!(
        answer(&world, "erin", "erin@example.com").await,
        Answer::CheckYourMail
    );
    for name in ["alice", "erin"] {
        assert!(
            find(&world, name).await.is_some(),
            "{name} registered again"
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An activation link ends with the registration window: one mailed again later is capped at the
/// window's end, the link no longer activates once it passed, and no link is mailed after it.
pub(super) async fn activation_links_end_with_the_window(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    world.clock.set(at(T0 + 2000));
    // A policy whose allowance takes a second new link within the hour.
    let links = || {
        MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            allowance(&[(4, 3600)]),
            allowance(&[(4, 86_400)]),
        )
    };
    let (resending, worker) = world.flows_with(FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        PasswordSignIn::Enabled,
        MailPolicies {
            password_reset: links(),
            activation: links(),
            email_change: links(),
        },
        #[cfg(feature = "mfa")]
        email_codes(),
        allowance(&[(1, 3600), (3, 86_400)]),
        super::product_hooks::origins(),
    ));
    let running = start(worker);
    resending
        .request_activation("alice", &REQUEST, "request")
        .expect("queued");
    running.drain().await;
    let resent = world
        .mails()
        .await
        .into_iter()
        .rev()
        .find(|sent| sent.flow == MailFlow::Activation)
        .expect("a mail");
    assert!(
        !resent.repeat,
        "a new link: less than half the old one was left"
    );
    assert_eq!(
        resent.expires_at,
        Some(at(T0 + 3600)),
        "capped at the window's end, not an hour from now"
    );
    world.clock.set(at(T0 + 3600));
    let (flows, _worker) = world.flows();
    assert!(
        matches!(
            confirm(&flows, &resent.link, PASSWORD).await,
            Activation::LinkNotValid
        ),
        "the link ended with the window"
    );
    let mailed = mails_of(&world, MailFlow::Activation, "alice@example.com").await;
    let profile_locks = world.hooks.0.profile_locks.load(Ordering::SeqCst);
    // The resend policy's allowance takes another new link: only the window refuses it.
    let (resending, worker) = world.flows_with(FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        PasswordSignIn::Enabled,
        MailPolicies {
            password_reset: links(),
            activation: links(),
            email_change: links(),
        },
        #[cfg(feature = "mfa")]
        email_codes(),
        allowance(&[(1, 3600), (3, 86_400)]),
        super::product_hooks::origins(),
    ));
    let running = start(worker);
    resending
        .request_activation("alice", &REQUEST, "request")
        .expect("queued");
    running.drain().await;
    assert_eq!(
        mails_of(&world, MailFlow::Activation, "alice@example.com").await,
        mailed,
        "no link after the window: the account awaits its removal"
    );
    assert_eq!(
        world.hooks.0.profile_locks.load(Ordering::SeqCst),
        profile_locks,
        "refused before the product's hooks, not by a link that cannot be issued"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An account activated between the removal's read and its lock is judged again under the lock
/// and stays (on `SQLite` too).
pub(super) async fn an_account_activated_meanwhile_stays(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    world.clock.set(at(T0 + 3600));
    let (flows, _worker) = world.flows();
    let scenario = Scenario::new();
    let selected = scenario.arm("unactivated.selected").expect("arm");
    let removal = {
        let flows = flows.clone();
        scenario.spawn(
            "removal",
            async move { flows.delete_unactivated(limit()).await },
        )
    };
    let paused = selected.reached().await.expect("alice is a candidate");
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET email_standing = 'proven', email_proven_at = created_at \
             WHERE username = 'alice'"
        ))
        .await
        .expect("alice activated");
    // Every page's read reaches the point; only the first one, alice's, is the race.
    selected.disarm();
    paused.release();
    assert_eq!(
        removal
            .join()
            .await
            .expect("removal")
            .expect("upkeep")
            .accounts,
        0,
        "judged again under the lock: alice is activated now"
    );
    assert!(find(&world, "alice").await.is_some(), "alice stays");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Accounts the product keeps and accounts whose removal fails never stall the removal: with
/// `limit` of them first in the run's order (`held_until`, then the name), the run pages past them
/// and removes the one behind. A kept account's transaction rolls back, what the hook wrote and
/// the hold's delete included; a failing one is counted as skipped.
pub(super) async fn kept_and_failing_accounts_do_not_stall_the_removal(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    for name in ["kept1", "failing", "removed"] {
        registered(&world, name).await;
    }
    let (kept, failing) = (
        find(&world, "kept1").await.expect("kept1").id(),
        find(&world, "failing").await.expect("failing").id(),
    );
    world.hooks.0.keep.lock().expect("keep").insert(kept);
    world
        .hooks
        .0
        .fail_removal
        .lock()
        .expect("fail")
        .insert(failing);
    world.clock.set(at(T0 + 3600));
    let (flows, _worker) = world.flows();
    let removed = flows
        .delete_unactivated(NonZeroU32::new(2).expect("limit"))
        .await
        .expect("a failing account does not fail the run");
    assert_eq!(
        (removed.accounts, removed.kept, removed.skipped),
        (1, 1, 1),
        "the run paged past the kept and the failing account"
    );
    for name in ["kept1", "failing"] {
        assert!(name_taken(&world, name).await, "{name} keeps its hold");
    }
    assert!(find(&world, "removed").await.is_none());
    let kept_account = find(&world, "kept1").await.expect("kept1 stays");
    assert!(
        !kept_account.must_change_password(),
        "the kept account's transaction rolled back what the hook wrote"
    );
    assert!(find(&world, "failing").await.is_some(), "failing stays");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An imported account awaiting activation has no registration window (47, 2026-12-10): with a
/// creation time long past, it survives the removal, gets its activation mail with the policy's
/// lifetime, and activates.
pub(super) async fn an_imported_account_is_never_removed(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 9, "awaiting_activation", "active").await;
    let hash: aster_forge_auth::credentials::PasswordHash =
        hasher().hash_password(PASSWORD).await.expect("hash");
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET password_hash = '{}' WHERE id = 9",
            hash.as_str()
        ))
        .await
        .expect("a password");
    world.clock.set(at(T0 + 30 * 86_400));
    let (flows, _worker) = world.flows();
    assert_eq!(
        flows
            .delete_unactivated(limit())
            .await
            .expect("upkeep")
            .accounts,
        0,
        "an imported account is never a candidate"
    );
    assert!(find(&world, "user9").await.is_some());
    deliver(&world, &[(MailFlow::Activation, "user9")]).await;
    let mail = world
        .mails()
        .await
        .into_iter()
        .find(|sent| sent.flow == MailFlow::Activation && sent.to == "user9@example.com")
        .expect("the activation mail");
    assert_eq!(
        mail.expires_at,
        Some(at(T0 + 30 * 86_400 + 3600)),
        "the policy's lifetime: no window caps it"
    );
    assert!(matches!(
        confirm(&flows, &mail.link, PASSWORD).await,
        Activation::Activated(_)
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A failure that is not one account's (the database) ends the run with the error, instead of
/// being skipped account after account.
pub(super) async fn a_store_error_ends_the_run(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    world
        .db
        .execute_sql("DROP TABLE aster_forge_auth_verification_cooldowns")
        .await
        .expect("drop");
    world.clock.set(at(T0 + 3600));
    let (flows, _worker) = world.flows();
    assert!(
        flows.delete_unactivated(limit()).await.is_err(),
        "the run ends with the store's error"
    );
    assert!(find(&world, "alice").await.is_some(), "nothing was removed");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A key into the account table the product's hook leaves refuses one account's removal: it is
/// skipped, and the rest of the run goes on.
pub(super) async fn a_referenced_account_is_skipped(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    registered(&world, "bobby").await;
    let alice = find(&world, "alice").await.expect("alice").id();
    for sql in [
        format!(
            "CREATE TABLE product_extras (account_id BIGINT NOT NULL, \
             FOREIGN KEY (account_id) REFERENCES {ACCOUNTS_TABLE} (id) ON DELETE RESTRICT)"
        ),
        format!(
            "INSERT INTO product_extras (account_id) VALUES ({})",
            alice.get()
        ),
    ] {
        world.db.execute_sql(&sql).await.expect(&sql);
    }
    world.clock.set(at(T0 + 3600));
    let (flows, _worker) = world.flows();
    let removed = flows.delete_unactivated(limit()).await.expect("upkeep");
    assert_eq!(
        (removed.accounts, removed.skipped),
        (1, 1),
        "bobby; alice is still referenced"
    );
    assert!(find(&world, "alice").await.is_some());
    assert!(find(&world, "bobby").await.is_none());
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A product trigger that refuses an account's delete with an integrity error (`SQLite`'s
/// `RAISE(ABORT)`, the same code as its `RESTRICT` keys) skips that account, and the run goes on.
pub(super) async fn a_refusing_trigger_is_skipped() {
    let (database, db) = Backend::Sqlite.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    registered(&world, "bobby").await;
    world
        .db
        .execute_sql(&format!(
            "CREATE TRIGGER keep_alice BEFORE DELETE ON {ACCOUNTS_TABLE} \
             WHEN OLD.username = 'alice' BEGIN SELECT RAISE(ABORT, 'kept'); END"
        ))
        .await
        .expect("trigger");
    world.clock.set(at(T0 + 3600));
    let (flows, _worker) = world.flows();
    let removed = flows.delete_unactivated(limit()).await.expect("upkeep");
    assert_eq!(
        (removed.accounts, removed.skipped),
        (1, 1),
        "bobby; the trigger keeps alice"
    );
    assert!(find(&world, "alice").await.is_some());
    assert!(find(&world, "bobby").await.is_none());
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An account another transaction holds delays the release, never skips it (`PostgreSQL` and
/// `MySQL`): with alice's account held, a resend for her, an activation with her link and a sign-in
/// after the window all answer without waiting for the lock (none of the paths a registrant
/// reaches holds it), and the removal waits for it, then releases her name and carol's (a
/// taken address, the same position in the order) in the same run. Skipping would let alice's
/// owner hold her name back past carol's, which tells a free address from a taken one.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_held_account_delays_the_release_without_skipping(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    assert_eq!(
        answer(&world, "carol", "alice@example.com").await,
        Answer::CheckYourMail,
        "carol is held: alice's address is taken"
    );
    world.clock.set(at(T0 + 3600));
    let mut connections = independent_connections(&database, 2).await;
    let removal_db = connections.pop().expect("removal");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET updated_at = updated_at WHERE username = 'alice'"
        ))
        .await
        .expect("hold alice");
    registrant_paths_do_not_wait(&world).await;

    let ready = ready_on(&removal_db, &world.clock).await;
    let (removing, _worker) = AccountFlows::new(
        flow_stores(&ready, &removal_db, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
    );
    let session = Session::of(&removal_db).await.unwrap().expect("not SQLite");
    let mut task = tokio::spawn(async move { removing.delete_unactivated(limit()).await });
    wait_for_lock_waiter(
        &world.db,
        &[session],
        &mut task,
        "the removal waits for alice's account",
    )
    .await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    let removed = task.await.expect("task").expect("upkeep");
    assert_eq!(
        (removed.accounts, removed.holds),
        (1, 1),
        "alice and carol in the same run: the held account was waited for, not skipped"
    );
    for name in ["alice", "carol"] {
        assert!(!name_taken(&world, name).await, "{name} is free");
    }
    holder.close().await.expect("close");
    removal_db.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Whether `name` is taken for a new registration: an account has it, live or deleted, or a hold
/// (a placeholder holds nothing).
async fn name_taken(world: &World, name: &str) -> bool {
    let backend = world.db.get_database_backend();
    let (first, second, epoch) = if backend == DatabaseBackend::Postgres {
        ("$1", "$2", "$3")
    } else {
        ("?", "?", "?")
    };
    let rows = world
        .db
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "SELECT username FROM {ACCOUNTS_TABLE} WHERE username = {first} \
                 UNION ALL SELECT username FROM {HOLDS} WHERE username = {second} \
                 AND held_until > {epoch}"
            ),
            [name.into(), name.into(), at(0).into()],
        ))
        .await
        .expect("query");
    !rows.is_empty()
}

/// Inserts a hold on `name` until `until`, as a registration with a taken address leaves one.
pub(super) async fn seed_hold(world: &World, name: &str, until: DateTime<Utc>) {
    let backend = world.db.get_database_backend();
    let placeholders = if backend == DatabaseBackend::Postgres {
        "$1, $2"
    } else {
        "?, ?"
    };
    world
        .db
        .execute_raw(Statement::from_sql_and_values(
            backend,
            format!("INSERT INTO {HOLDS} (username, held_until) VALUES ({placeholders})"),
            [name.into(), until.into()],
        ))
        .await
        .expect("a hold");
}

/// An administrator's create with alice's address, committed: the claim's placeholder stays,
/// holding nothing (only a registration awaiting activation holds the name).
async fn claimed_only(accounts: &AccountStore, db: &DatabaseConnection, name: &str) {
    let username = UsernamePolicy::ASCII_4_TO_16.parse(name).expect("username");
    let email = NormalizedEmail::parse("alice@example.com").expect("address");
    let hash: PasswordHash = hasher().hash_password(PASSWORD).await.expect("hash");
    with_transaction(&AuthConnection::new(db), async |auth| {
        let created = create_account(
            accounts,
            auth,
            NewAccount {
                username: &username,
                email: &email,
                password: &aster_forge_auth::accounts::test_support::new_password_hash(
                    hash.clone(),
                ),
                must_change_password: false,
            },
        )
        .await?;
        assert!(
            matches!(created, Created::EmailTaken(_)),
            "alice's address is taken"
        );
        Ok::<_, aster_forge_auth::accounts::AccountStoreError>(())
    })
    .await
    .expect("claimed");
}

/// The removal of the last account, one that never activated, does not offer first-run setup
/// again: whether an account ever existed is recorded with the first one and never deleted. Its
/// name and address register again.
pub(super) async fn the_last_removal_keeps_setup_closed(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    assert!(
        !world.accounts.any_ever_in(&world.db).await.expect("any"),
        "no account yet: setup is open"
    );
    registered(&world, "alice").await;
    assert!(world.accounts.any_ever_in(&world.db).await.expect("any"));
    world.clock.set(at(T0 + 3600));
    let (flows, _worker) = world.flows();
    assert_eq!(
        flows
            .delete_unactivated(limit())
            .await
            .expect("upkeep")
            .accounts,
        1
    );
    assert!(
        find(&world, "alice").await.is_none(),
        "the only account is gone"
    );
    assert!(
        world.accounts.any_ever_in(&world.db).await.expect("any"),
        "an account existed: first-run setup stays closed"
    );
    assert_eq!(
        answer(&world, "alice", "alice@example.com").await,
        Answer::CheckYourMail
    );
    assert!(
        find(&world, "alice").await.is_some(),
        "the name and the address registered again"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Waiting out the window cannot tell a free address from a taken one, whatever the backlog and
/// the limit: two instances, alike but for the address alice registers with (free in one, taken
/// in the other), with earlier holds and accounts in front of hers, run the removal with a limit
/// of 1, run after run; after each, her name is free in both or in neither.
pub(super) async fn a_name_is_freed_alike_behind_a_backlog(backend: Backend) {
    /// Holds expiring before alice's, more than any number of passes a run once made.
    const BACKLOG: i64 = 65;
    let (free_database, free_db) = backend.open().await;
    let (taken_database, taken_db) = backend.open().await;
    let worlds = [world(free_db).await, world(taken_db).await];
    for (world, owner) in worlds
        .iter()
        .zip(["owner@example.com", "alice@example.com"])
    {
        for index in 0..BACKLOG {
            seed_hold(world, &format!("backlog{index:02}"), at(T0 + 3000 + index)).await;
        }
        for name in ["early1", "early2"] {
            registered(world, name).await;
        }
        assert_eq!(answer(world, "owner", owner).await, Answer::CheckYourMail);
        world.clock.set(at(T0 + 5));
        assert_eq!(
            answer(world, "alice", "alice@example.com").await,
            Answer::CheckYourMail
        );
        world.clock.set(at(T0 + 3605));
    }
    assert!(
        find(&worlds[0], "alice").await.is_some(),
        "free: an account"
    );
    assert!(find(&worlds[1], "alice").await.is_none(), "taken: a hold");
    let one = NonZeroU32::new(1).expect("limit");
    let mut runs = 0;
    loop {
        runs += 1;
        let (mut taken, mut freed) = (Vec::new(), Vec::new());
        for world in &worlds {
            let (flows, _worker) = world.flows();
            let removed = flows.delete_unactivated(one).await.expect("upkeep");
            freed.push(removed.holds + removed.accounts);
            taken.push(name_taken(world, "alice").await);
        }
        assert_eq!(
            taken[0], taken[1],
            "after run {runs}: alice's name is free in both instances or in neither"
        );
        assert_eq!(freed, [1, 1], "run {runs}: one name in each");
        if !taken[0] {
            break;
        }
        assert!(runs < 100, "alice's name is freed");
    }
    assert_eq!(
        runs,
        BACKLOG + 4,
        "the backlog, early1, early2 and owner first, then alice"
    );
    for world in worlds {
        world.db.close().await.expect("close");
    }
    free_database.cleanup().await;
    taken_database.cleanup().await;
}

/// A name held between the placeholders' select and their delete keeps its hold: the delete is
/// fenced on the row being a placeholder still (on `SQLite` too, where nothing else protects it).
pub(super) async fn a_hold_taken_while_placeholders_go_survives(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    claimed_only(&world.accounts, &world.db, "dave").await;
    let (flows, worker) = world.flows();
    let scenario = Scenario::new();
    let selected = scenario
        .arm("username_holds.placeholders_selected")
        .expect("arm");
    let upkeep = {
        let flows = flows.clone();
        scenario.spawn(
            "upkeep",
            async move { flows.delete_unactivated(limit()).await },
        )
    };
    let paused = selected
        .reached()
        .await
        .expect("the upkeep selected dave's placeholder");
    let running = start(worker);
    assert_eq!(
        register_as(
            &world,
            &flows,
            "dave",
            "alice@example.com",
            Product::Commits
        )
        .await
        .expect("registered"),
        Answer::CheckYourMail,
        "held now, for an hour"
    );
    running.drain().await;
    selected.disarm();
    paused.release();
    assert_eq!(
        upkeep
            .join()
            .await
            .expect("upkeep")
            .expect("delete")
            .placeholders,
        0,
        "dave's row is not the placeholder it selected"
    );
    assert!(name_taken(&world, "dave").await, "the hold survives");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The placeholders' upkeep waits for no registration (`PostgreSQL` and `MySQL`): with a
/// placeholder claimed by an uncommitted registration, the run returns at once and skips it.
#[cfg(feature = "database-container-tests")]
pub(super) async fn the_upkeep_skips_a_claimed_name(backend: Backend) {
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    claimed_only(&world.accounts, &world.db, "dave").await;
    let racing = independent_connections(&database, 1)
        .await
        .pop()
        .expect("racing");
    let racing_accounts =
        AccountStore::connect(&ready_on(&racing, &world.clock).await, ()).expect("accounts");
    let (claimed, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let claiming = {
        let (claimed, release) = (claimed.clone(), release.clone());
        let hash: PasswordHash = hasher().hash_password(PASSWORD).await.expect("hash");
        tokio::spawn(async move {
            let username = UsernamePolicy::ASCII_4_TO_16
                .parse("dave")
                .expect("username");
            let email = NormalizedEmail::parse("alice@example.com").expect("address");
            with_transaction(&AuthConnection::new(&racing), async |auth| {
                let created = create_account(
                    &racing_accounts,
                    auth,
                    NewAccount {
                        username: &username,
                        email: &email,
                        password: &aster_forge_auth::accounts::test_support::new_password_hash(
                            hash.clone(),
                        ),
                        must_change_password: false,
                    },
                )
                .await?;
                assert!(matches!(created, Created::EmailTaken(_)));
                claimed.notify_one();
                release.notified().await;
                Ok::<_, aster_forge_auth::accounts::AccountStoreError>(())
            })
            .await
            .expect("the claim commits");
            racing.close().await.expect("close");
        })
    };
    claimed.notified().await;
    let (flows, _worker) = world.flows();
    let removed = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        flows.delete_unactivated(limit()),
    )
    .await
    .expect("the upkeep does not wait for the claim")
    .expect("upkeep");
    assert_eq!(removed.placeholders, 0, "dave's claimed row is skipped");
    release.notify_one();
    claiming.await.expect("claiming");
    assert_eq!(
        flows
            .delete_unactivated(limit())
            .await
            .expect("upkeep")
            .placeholders,
        1,
        "once the claim committed, the next run deletes dave's placeholder"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The release's wait for a held account ends at the policy's delivery deadline (`PostgreSQL` and
/// `MySQL`): the wait is cancelled on the server, the run ends with `PastDeadline`, and nothing of
/// the release committed; the next run, once the holder is gone, removes the account.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_release_waits_no_longer_than_the_deadline(backend: Backend) {
    use aster_forge_auth::flows::FlowError;
    use aster_forge_db::DbError;
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    world.clock.set(at(T0 + 3600));
    let holder = independent_connections(&database, 1)
        .await
        .pop()
        .expect("holder");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET updated_at = updated_at WHERE username = 'alice'"
        ))
        .await
        .expect("hold alice");
    let (flows, _worker) = world.flows_with(
        policy(PasswordSignIn::Enabled).with_delivery_deadline(DeliveryDeadline::secs::<1>()),
    );
    let ended = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        flows.delete_unactivated(limit()),
    )
    .await
    .expect("the release's wait ends at the deadline");
    assert!(
        matches!(
            ended,
            Err(FlowError::Database(DbError::PastDeadline { .. }))
        ),
        "the run ends past the deadline: {ended:?}"
    );
    assert!(name_taken(&world, "alice").await, "nothing was released");
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    assert_eq!(
        flows
            .delete_unactivated(limit())
            .await
            .expect("upkeep")
            .accounts,
        1,
        "the next run removes her"
    );
    holder.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A resend for alice, a reset of her address, an activation with her (ended) link and a sign-in,
/// each answered without waiting for her account's lock, which another transaction holds: every
/// flow's delivery refuses an account past its window before the lock, the link is refused before
/// the lock, and sign-in never finds an account awaiting activation (a sign-in locks the account
/// only after the verifier accepted the password, which it never does here).
#[cfg(feature = "database-container-tests")]
async fn registrant_paths_do_not_wait(world: &World) {
    let (resending, worker) = world.flows();
    let running = start(worker);
    resending
        .request_activation("alice", &REQUEST, "request")
        .expect("queued");
    tokio::time::timeout(std::time::Duration::from_secs(10), running.drain())
        .await
        .expect("a resend after the window does not wait for the account's lock");
    let (resetting, worker) = world.flows();
    let running = start(worker);
    resetting
        .request_password_reset("alice@example.com", &REQUEST, "request")
        .expect("queued");
    tokio::time::timeout(std::time::Duration::from_secs(10), running.drain())
        .await
        .expect("a reset after the window does not wait for the account's lock");
    assert_eq!(
        mails_of(world, MailFlow::PasswordReset, "alice@example.com").await,
        0,
        "no reset for an account awaiting its removal"
    );
    let link = super::activation::last_link(world, "alice@example.com").await;
    assert!(
        matches!(
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                confirm(&resending, &link, PASSWORD),
            )
            .await
            .expect("an activation after the window does not wait for the account's lock"),
            Activation::LinkNotValid
        ),
        "the link ended with the window"
    );
    let signed_in = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        world.credentials.verify(
            aster_forge_auth::credentials::CredentialAttempt {
                identifier: "alice",
                password: PASSWORD,
                source: client("192.0.2.1"),
            },
            |identifier: &aster_forge_validation::identity::login::LoginIdentifier| {
                let identifier = identifier.clone();
                let accounts = world.accounts.clone();
                let db = world.db.clone();
                async move { accounts.find_login_in(&db, &identifier).await }
            },
        ),
    )
    .await
    .expect("a sign-in after the window does not wait for the account's lock")
    .expect("verified");
    assert!(
        !matches!(
            signed_in,
            aster_forge_auth::credentials::CredentialOutcome::Accepted(_)
        ),
        "an account awaiting activation does not sign in"
    );
}
