//! Accounts that never activated are removed one registration window (an hour here) after their
//! registration, together with the expired holds, so a free address and a taken one look the
//! same afterwards too (47, 2026-12-09).

use std::num::NonZeroU32;

use aster_forge_auth::flows::{Activation, Removed};

use super::activation::confirm;
use super::registration::{Answer, PASSWORD, answer, find, mails_of, registered};
use super::*;

fn limit() -> NonZeroU32 {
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
        Removed {
            holds: 4,
            accounts: 0,
            kept: 0
        },
        "a second before the window ends: the four placeholders, no hold, no account"
    );
    world.clock.set(at(T0 + 3600));
    assert_eq!(
        flows.delete_unactivated(limit()).await.expect("upkeep"),
        Removed {
            holds: 1,
            accounts: 1,
            kept: 1
        },
        "erin's hold and alice, together; dave kept"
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
        links(),
        links(),
        allowance(&[(1, 3600), (3, 86_400)]),
    ));
    let running = start(worker);
    resending
        .request_activation("alice", "request")
        .expect("queued");
    running.drain().await;
    let resent = world
        .hooks
        .mails()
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
    let mailed = mails_of(&world, MailFlow::Activation, "alice@example.com");
    let profile_locks = world.hooks.0.profile_locks.load(Ordering::SeqCst);
    // The resend policy's allowance takes another new link: only the window refuses it.
    let (resending, worker) = world.flows_with(FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        PasswordSignIn::Enabled,
        links(),
        links(),
        allowance(&[(1, 3600), (3, 86_400)]),
    ));
    let running = start(worker);
    resending
        .request_activation("alice", "request")
        .expect("queued");
    running.drain().await;
    assert_eq!(
        mails_of(&world, MailFlow::Activation, "alice@example.com"),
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
/// `limit` of them first in id order, the run pages past them and removes the one behind. A kept
/// account's transaction rolls back, what the hook wrote included.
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
        (removed.accounts, removed.kept),
        (1, 1),
        "the run paged past the kept and the failing account"
    );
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
        .hooks
        .mails()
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
    assert_eq!(removed.accounts, 1, "bobby; alice is still referenced");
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
    assert_eq!(removed.accounts, 1, "bobby; the trigger keeps alice");
    assert!(find(&world, "alice").await.is_some());
    assert!(find(&world, "bobby").await.is_none());
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An account another transaction holds is skipped, not waited for (`PostgreSQL` and `MySQL`): an
/// activation or an administrator that holds it wins, and the next run removes it.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_held_account_is_skipped(backend: Backend) {
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    world.clock.set(at(T0 + 3600));
    let holder = independent_connections(&database, 1)
        .await
        .pop()
        .expect("holder");
    let holding = aster_forge_db::transaction::begin(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET updated_at = updated_at WHERE username = 'alice'"
        ))
        .await
        .expect("hold alice");
    let (flows, _worker) = world.flows();
    let removed = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        flows.delete_unactivated(limit()),
    )
    .await
    .expect("the removal does not wait for the holder")
    .expect("upkeep");
    assert_eq!(removed.accounts, 0, "alice is held: skipped");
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
