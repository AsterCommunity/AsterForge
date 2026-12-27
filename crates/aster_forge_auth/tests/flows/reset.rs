//! The password reset by a mailed link (§3.3): the preview, the confirmation under the account's
//! lock, what an unproven account loses, and what refuses it.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::credentials::{
    CredentialAttempt, CredentialOutcome, DEFAULT_MAX_PASSWORD_BYTES,
};
use aster_forge_auth::flows::{EmailChangeRequest, PasswordReset, ResetPreview};
use aster_forge_validation::identity::login::LoginIdentifier;

use super::activation::last_link;
use super::admin::sessions;
use super::email_change::{change_links, request, signed_in};
use super::registration::{find, registered};
use super::*;

const NEW_PASSWORD: &str = "a brand new password";
/// Over the verifier's password limit: a refusal that comes before the hash answers "link not
/// valid" for it, one after it "too long".
fn too_long() -> String {
    "x".repeat(DEFAULT_MAX_PASSWORD_BYTES.get::<usize>() + 1)
}

pub(super) async fn confirm_reset(
    flows: &AccountFlows<Hooks>,
    link: &str,
    password: &str,
) -> PasswordReset {
    flows
        .confirm_password_reset(link, password, &"reset")
        .await
        .expect("confirm the reset")
}

async fn preview(flows: &AccountFlows<Hooks>, link: &str) -> ResetPreview {
    flows
        .preview_password_reset(link)
        .await
        .expect("preview the reset")
}

/// Mails a reset link to `to` and returns it.
pub(super) async fn reset_link(world: &World, to: &str) -> String {
    deliver(world, &[(MailFlow::PasswordReset, to)]).await;
    let mail = world
        .mails()
        .await
        .into_iter()
        .rev()
        .find(|sent| sent.to == to)
        .expect("a mail");
    assert_eq!(mail.flow, MailFlow::PasswordReset, "{to}: a reset link");
    mail.link
}

/// Whether `name` signs in with `password`, through the product's verifier.
pub(super) async fn signs_in(world: &World, name: &str, password: &str) -> bool {
    let outcome = world
        .credentials
        .verify(
            CredentialAttempt {
                identifier: name,
                password,
                source: client("192.0.2.1"),
            },
            |identifier: &LoginIdentifier| {
                let identifier = identifier.clone();
                let accounts = world.accounts.clone();
                let db = world.db.clone();
                async move { accounts.find_login_in(&db, &identifier).await }
            },
        )
        .await
        .expect("verified");
    matches!(outcome, CredentialOutcome::Accepted(_))
}

/// The "password changed" notices in the outbox, by address.
async fn notices(world: &World) -> Vec<String> {
    world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT to_address FROM aster_forge_mail_outbox \
             WHERE template_code = 'password_changed' AND status <> 'superseded' ORDER BY id",
        ))
        .await
        .expect("notices")
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("address"))
        .collect()
}

async fn account(world: &World, id: i64) -> Account {
    world
        .accounts
        .find_in(&world.db, AccountId::new(id))
        .await
        .expect("find")
        .expect("live")
}

/// Everything a reset writes, to see that a refusal wrote none of it: the account row, the
/// links, the notices and the credentials the product removed.
async fn written(world: &World, id: i64) -> (Account, i64, Vec<String>, Vec<AccountId>) {
    (
        account(world, id).await,
        world.links().await,
        notices(world).await,
        world
            .hooks
            .0
            .credentials_removed
            .lock()
            .expect("removed")
            .clone(),
    )
}

fn events_of(audits: &[(AccountEvent, AccountId, String)], id: i64) -> Vec<AccountEvent> {
    audits
        .iter()
        .filter(|(_, account, _)| account.get() == id)
        .map(|(event, _, _)| *event)
        .collect()
}

/// A proven account: the preview says it keeps its credentials; the confirmation sets the
/// password (it signs in with it), keeps the address proven, bumps the session version, makes
/// the access review due, clears the allowance, spends the link, queues the notice, audits the
/// reset and wakes the outbox consumer. The product removes nothing. The link then answers "not
/// valid", in the preview too.
pub(super) async fn a_reset_sets_the_password(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "proven", "active").await;
    let link = reset_link(&world, "user1@example.com").await;
    let (flows, _worker) = world.flows();
    assert_eq!(preview(&flows, &link).await, ResetPreview::KeepsCredentials);
    let mut consumer = world.mail_wakeup.observe();
    let PasswordReset::Reset(done) = confirm_reset(&flows, &link, NEW_PASSWORD).await else {
        panic!("a live link resets");
    };
    assert_eq!(
        done.credentials(),
        ResetCredentials::Kept,
        "a proven account keeps them"
    );
    assert_eq!(done.first_factor().account(), AccountId::new(1));
    assert_eq!(done.first_factor().session_version().value(), 2);
    let after = account(&world, 1).await;
    assert!(after.standing().is_proven());
    assert!(after.has_password());
    assert!(!after.must_change_password());
    assert!(after.access_review_due(), "the review is due");
    assert_eq!(after.session_version().value(), 2, "every session ended");
    assert!(signs_in(&world, "user1", NEW_PASSWORD).await);
    assert_eq!(world.reset_slots(1).await, 0, "the allowance is cleared");
    assert_eq!(notices(&world).await, ["user1@example.com"]);
    assert!(consumer.take(), "the notice woke the outbox consumer");
    assert!(
        world
            .hooks
            .0
            .credentials_removed
            .lock()
            .expect("removed")
            .is_empty()
    );
    assert_eq!(
        events_of(&world.audits().await, 1),
        [AccountEvent::ResetMailed, AccountEvent::PasswordReset]
    );
    assert!(matches!(
        confirm_reset(&flows, &link, "yet another password").await,
        PasswordReset::LinkNotValid
    ));
    assert_eq!(preview(&flows, &link).await, ResetPreview::LinkNotValid);
    assert!(
        signs_in(&world, "user1", NEW_PASSWORD).await,
        "a spent link changes nothing"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Two resets in a row: the second link replaced nothing it shouldn't (the first was spent),
/// and both "password changed" notices stay, each reporting its own change, where a link mailed
/// again replaces the unsent one (#149).
pub(super) async fn each_password_change_keeps_its_notice(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 9, "proven", "active").await;
    let (flows, _worker) = world.flows();
    for password in [NEW_PASSWORD, "a second new password"] {
        let link = reset_link(&world, "user9@example.com").await;
        assert!(matches!(
            confirm_reset(&flows, &link, password).await,
            PasswordReset::Reset(_)
        ));
    }
    assert_eq!(
        notices(&world).await,
        ["user9@example.com", "user9@example.com"],
        "neither notice superseded"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An unchecked account: the preview says the reset removes its credentials; the confirmation
/// has the product remove them (second factors are the product's to keep) and proves the
/// address, with both events audited. A malformed link, an unknown one and a password over the
/// verifier's limit are refused with nothing written.
pub(super) async fn an_unproven_reset_removes_credentials(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 2, "unchecked", "active").await;
    let link = reset_link(&world, "user2@example.com").await;
    let (flows, _worker) = world.flows();
    let before = written(&world, 2).await;
    for refused in ["not a link", &"A".repeat(43)] {
        assert_eq!(preview(&flows, refused).await, ResetPreview::LinkNotValid);
        assert!(
            matches!(
                confirm_reset(&flows, refused, &too_long()).await,
                PasswordReset::LinkNotValid
            ),
            "refused before the hash"
        );
    }
    assert!(matches!(
        confirm_reset(&flows, &link, &too_long()).await,
        PasswordReset::PasswordRejected(_)
    ));
    // Too short is the same answer, and the link stays usable.
    assert!(matches!(
        confirm_reset(&flows, &link, "short").await,
        PasswordReset::PasswordRejected(_)
    ));
    assert_eq!(written(&world, 2).await, before, "nothing written");
    assert_eq!(
        preview(&flows, &link).await,
        ResetPreview::RemovesCredentials
    );
    let PasswordReset::Reset(done) = confirm_reset(&flows, &link, NEW_PASSWORD).await else {
        panic!("a live link resets");
    };
    assert_eq!(done.credentials(), ResetCredentials::Removed);
    assert_eq!(
        *world.hooks.0.credentials_removed.lock().expect("removed"),
        [AccountId::new(2)],
        "through the product's hook"
    );
    assert!(
        account(&world, 2).await.standing().is_proven(),
        "the mail proved it"
    );
    assert_eq!(
        events_of(&world.audits().await, 2),
        [
            AccountEvent::ResetMailed,
            AccountEvent::PasswordReset,
            AccountEvent::CredentialsRemoved
        ]
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An assumed account (the provider vouched for its address, or the instance's rules accepted
/// it without mail): a reset keeps its credentials, as for a proven account. No removal hook,
/// no `CredentialsRemoved` audit, and the preview says they stay (47, #1013).
pub(super) async fn an_assumed_reset_keeps_credentials(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 6, "assumed", "active").await;
    let link = reset_link(&world, "user6@example.com").await;
    let (flows, _worker) = world.flows();
    assert_eq!(preview(&flows, &link).await, ResetPreview::KeepsCredentials);
    let PasswordReset::Reset(done) = confirm_reset(&flows, &link, NEW_PASSWORD).await else {
        panic!("a live link resets");
    };
    assert_eq!(
        done.credentials(),
        ResetCredentials::Kept,
        "an assumed account keeps its credentials"
    );
    assert!(
        world
            .hooks
            .0
            .credentials_removed
            .lock()
            .expect("removed")
            .is_empty(),
        "the product's removal hook is not called"
    );
    assert!(account(&world, 6).await.standing().is_proven());
    assert_eq!(
        events_of(&world.audits().await, 6),
        [AccountEvent::ResetMailed, AccountEvent::PasswordReset],
        "no CredentialsRemoved audit"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// With feature `external`, an unchecked account's reset removes its external identities too,
/// Forge's part of its credentials, before the product's hook (O27's reset path; the deletion's
/// is `external::sign_in::tests::deletion`); a proven or assumed account keeps its identity.
#[cfg(feature = "external")]
pub(super) async fn an_unproven_reset_removes_the_external_identities(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 2, "unchecked", "active").await;
    seed(&world.db, 3, "proven", "active").await;
    seed(&world.db, 5, "assumed", "active").await;
    for (account, subject) in [(2, "s2"), (3, "s3"), (5, "s5")] {
        world
            .db
            .execute_sql(&format!(
                "INSERT INTO aster_forge_external_auth_identities \
                 (account_id, provider_id, identity_namespace, subject, created_at, updated_at) \
                 VALUES ({account}, 1, 'https://idp.example', '{subject}', \
                 '2026-01-01 00:00:00', '2026-01-01 00:00:00')"
            ))
            .await
            .expect("identity");
    }
    let identities = async |account: i64| {
        let sql = format!(
            "SELECT COUNT(*) FROM aster_forge_external_auth_identities WHERE account_id = {account}"
        );
        world
            .db
            .query_one_raw(Statement::from_string(world.db.get_database_backend(), sql))
            .await
            .expect("count")
            .expect("a row")
            .try_get_by_index::<i64>(0)
            .expect("count")
    };
    let link = reset_link(&world, "user2@example.com").await;
    let (flows, _worker) = world.flows();
    let PasswordReset::Reset(done) = confirm_reset(&flows, &link, NEW_PASSWORD).await else {
        panic!("a live link resets");
    };
    assert_eq!(
        done.credentials(),
        ResetCredentials::Removed,
        "the account was unproven"
    );
    assert_eq!(identities(2).await, 0, "its identity is gone");
    assert_eq!(identities(3).await, 1, "another account's stays");
    let link = reset_link(&world, "user5@example.com").await;
    let PasswordReset::Reset(done) = confirm_reset(&flows, &link, NEW_PASSWORD).await else {
        panic!("a live link resets");
    };
    assert_eq!(
        done.credentials(),
        ResetCredentials::Kept,
        "an assumed account keeps its provider"
    );
    assert_eq!(
        identities(5).await,
        1,
        "the assumed account's identity stays"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The registrant's kept link (review-623 M1): an email change to an address the registrant
/// owns, requested before the owner resets and kept unused, is dead after the reset, so it can't
/// move the address and take the account back with a reset of its own. Every other link and code
/// of the account goes with the reset, a proven account's too.
pub(super) async fn links_issued_before_a_reset_die_with_it(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let sessions = sessions(&world).await;
    for (id, standing) in [(8, "unchecked"), (9, "proven")] {
        seed(&world.db, id, standing, "active").await;
        let proof = signed_in(&world, &sessions, id).await;
        let attacker = format!("attacker{id}@example.com");
        let (flows, _worker) = world.flows();
        assert_eq!(
            request(&flows, &proof, &attacker).await,
            EmailChangeRequest::Sent,
            "{standing}: the registrant's email change"
        );
        assert!(
            !last_link(&world, &attacker).await.is_empty(),
            "{standing}: the change link mailed"
        );
        assert_eq!(change_links(&world, id).await, 1, "{standing}: kept, live");
        let link = reset_link(&world, &format!("user{id}@example.com")).await;
        assert!(matches!(
            confirm_reset(&flows, &link, NEW_PASSWORD).await,
            PasswordReset::Reset(_)
        ));
        // The row is gone: no lookup can find the kept link any more. (No session could confirm
        // it either: the reset ended the sessions, and the access review it made due keeps a new
        // one restricted.)
        assert_eq!(
            change_links(&world, id).await,
            0,
            "{standing}: the kept link died with the reset"
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A live link the account no longer takes. Disabled, or at another address:
/// refused before the lock, with nothing written and no hash (a password over the limit is
/// answered "link not valid", not "too long"). No profile, or not admitted by the product:
/// refused under the lock, with only the refusal audited. Either way the link stays live, and
/// works once the account takes it again.
pub(super) async fn a_refused_reset_writes_only_its_audit(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 3, "assumed", "active").await;
    let link = reset_link(&world, "user3@example.com").await;
    let (flows, _worker) = world.flows();
    let before = written(&world, 3).await;
    let audits = world.audits().await.len();
    for (change, undo) in [
        ("status = 'disabled'", "status = 'active'"),
        ("email = 'moved@example.com'", "email = 'user3@example.com'"),
    ] {
        let set = |columns: &str| format!("UPDATE {ACCOUNTS_TABLE} SET {columns} WHERE id = 3");
        world.db.execute_sql(&set(change)).await.expect("change");
        assert_eq!(
            preview(&flows, &link).await,
            ResetPreview::LinkNotValid,
            "{change}"
        );
        assert!(
            matches!(
                confirm_reset(&flows, &link, &too_long()).await,
                PasswordReset::LinkNotValid
            ),
            "{change}: refused before the hash"
        );
        world.db.execute_sql(&set(undo)).await.expect("undo");
        assert_eq!(
            world.audits().await.len(),
            audits,
            "{change}: before the lock"
        );
        assert_eq!(
            written(&world, 3).await,
            before,
            "{change}: nothing written"
        );
    }
    for refusal in [&world.hooks.0.not_admitted, &world.hooks.0.no_profile] {
        refusal.lock().expect("refusal").insert(AccountId::new(3));
        assert!(matches!(
            confirm_reset(&flows, &link, NEW_PASSWORD).await,
            PasswordReset::LinkNotValid
        ));
        refusal.lock().expect("refusal").clear();
    }
    assert_eq!(written(&world, 3).await, before, "nothing but the audit");
    assert_eq!(
        events_of(&world.audits().await, 3),
        [
            AccountEvent::ResetMailed,
            AccountEvent::ResetRefused,
            AccountEvent::ResetRefused
        ]
    );
    assert!(matches!(
        confirm_reset(&flows, &link, NEW_PASSWORD).await,
        PasswordReset::Reset(_)
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A link mailed while password sign-in is on stops working at once when it is switched off
/// (the preview too), with nothing written, and works again once it is back on, while live
/// (K5c checklist, K5a3 review).
pub(super) async fn password_sign_in_off_refuses_the_reset(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 4, "proven", "active").await;
    let link = reset_link(&world, "user4@example.com").await;
    let (flows, _worker) = world.flows();
    let before = written(&world, 4).await;
    let audits = world.audits().await.len();
    flows.set_policy(policy(PasswordSignIn::Disabled));
    assert_eq!(preview(&flows, &link).await, ResetPreview::LinkNotValid);
    assert!(
        matches!(
            confirm_reset(&flows, &link, &too_long()).await,
            PasswordReset::LinkNotValid
        ),
        "refused before the hash"
    );
    assert_eq!(written(&world, 4).await, before, "nothing written");
    assert_eq!(world.audits().await.len(), audits);
    flows.set_policy(policy(PasswordSignIn::Enabled));
    assert_eq!(preview(&flows, &link).await, ResetPreview::KeepsCredentials);
    assert!(matches!(
        confirm_reset(&flows, &link, NEW_PASSWORD).await,
        PasswordReset::Reset(_)
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A reset proves an account awaiting activation inside its window (K5c checklist): it leaves its
/// window, so the removal after the window leaves it alone, and it signs in with the new
/// password. Its credentials go (it was unproven).
pub(super) async fn a_reset_proves_an_account_awaiting_activation(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    let link = reset_link(&world, "alice@example.com").await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        preview(&flows, &link).await,
        ResetPreview::RemovesCredentials
    );
    let PasswordReset::Reset(done) = confirm_reset(&flows, &link, NEW_PASSWORD).await else {
        panic!("a reset inside the window");
    };
    assert_eq!(done.credentials(), ResetCredentials::Removed);
    let alice = find(&world, "alice").await.expect("alice");
    assert!(alice.standing().is_proven());
    assert_eq!(alice.registration_expires_at(), None, "out of its window");
    world.clock.set(at(T0 + 3600));
    let removed = flows
        .delete_unactivated(std::num::NonZeroU32::new(100).expect("limit"))
        .await
        .expect("upkeep");
    assert_eq!(removed.accounts, 0, "{removed:?}");
    assert!(find(&world, "alice").await.is_some(), "alice stays");
    assert!(signs_in(&world, "alice", NEW_PASSWORD).await);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A reset link of an account awaiting activation, still live once the account's window passed
/// (review-602): refused, in the preview too, with nothing written. On `PostgreSQL` and `MySQL`
/// the account's row is held meanwhile: the confirmation does not wait for it.
pub(super) async fn a_reset_past_the_window_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    world.clock.set(at(T0 + 1800));
    let link = reset_link(&world, "alice@example.com").await;
    world.clock.set(at(T0 + 3600));
    let id = find(&world, "alice").await.expect("alice").id().get();
    let before = written(&world, id).await;
    let audits = world.audits().await.len();
    let (flows, _worker) = world.flows();
    assert_eq!(preview(&flows, &link).await, ResetPreview::LinkNotValid);
    let holding = if matches!(backend, Backend::Sqlite) {
        None
    } else {
        let holding = aster_forge_db::transaction::begin_write(&world.db)
            .await
            .expect("begin");
        holding
            .execute_sql(&format!(
                "UPDATE {ACCOUNTS_TABLE} SET updated_at = updated_at WHERE id = {id}"
            ))
            .await
            .expect("hold the account");
        Some(holding)
    };
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        confirm_reset(&flows, &link, &too_long()),
    )
    .await
    .expect("a reset after the window does not wait for the account's lock");
    assert!(matches!(answer, PasswordReset::LinkNotValid), "{answer:?}");
    if let Some(holding) = holding {
        aster_forge_db::transaction::rollback(holding)
            .await
            .expect("rollback");
    }
    assert_eq!(written(&world, id).await, before, "nothing written");
    assert_eq!(world.audits().await.len(), audits);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Confirms `link` on connections of its own while another transaction holds account `id`'s row
/// (`PostgreSQL` and `MySQL`): once the confirmation waits for the lock, `meanwhile` runs (with
/// the confirming flows), then the holder commits. The confirmation's answer.
#[cfg(feature = "database-container-tests")]
async fn confirm_while_held(
    world: &World,
    database: &aster_forge_test::database::TestDatabase,
    id: i64,
    link: String,
    meanwhile: impl FnOnce(&AccountFlows<Hooks>),
) -> PasswordReset {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let mut connections = independent_connections(database, 2).await;
    let confirm_db = connections.pop().expect("confirm");
    let holder = connections.pop().expect("holder");
    let ready = ready_on(&confirm_db, &world.clock).await;
    let (confirming, _worker) = AccountFlows::new(
        flow_stores(&ready, &confirm_db, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
    );
    let switch = confirming.clone();
    let session = Session::of(&confirm_db).await.unwrap().expect("not SQLite");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET updated_at = updated_at WHERE id = {id}"
        ))
        .await
        .expect("hold the account");
    let mut task =
        tokio::spawn(async move { confirm_reset(&confirming, &link, NEW_PASSWORD).await });
    wait_for_lock_waiter(&world.db, &[session], &mut task, "the confirmation waits").await;
    meanwhile(&switch);
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    let answer = task.await.expect("task");
    holder.close().await.expect("close");
    confirm_db.close().await.expect("close");
    answer
}

/// Password sign-in switched off while the confirmation waits for the account's lock
/// (`PostgreSQL` and `MySQL`): the check under the lock refuses it, with only the refusal
/// audited.
#[cfg(feature = "database-container-tests")]
pub(super) async fn password_sign_in_off_meanwhile_refuses(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 5, "proven", "active").await;
    let link = reset_link(&world, "user5@example.com").await;
    let before = written(&world, 5).await;
    let answer = confirm_while_held(&world, &database, 5, link, |flows| {
        flows.set_policy(policy(PasswordSignIn::Disabled));
    })
    .await;
    assert!(matches!(answer, PasswordReset::LinkNotValid), "{answer:?}");
    assert_eq!(written(&world, 5).await, before, "nothing but the audit");
    assert_eq!(
        events_of(&world.audits().await, 5),
        [AccountEvent::ResetMailed, AccountEvent::ResetRefused]
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The registration window passing while the confirmation waits for the account's lock
/// (`PostgreSQL` and `MySQL`): the window is judged again by the lock's time, and the reset is
/// refused, with only the refusal audited; the account still awaits activation.
#[cfg(feature = "database-container-tests")]
pub(super) async fn the_window_passing_meanwhile_refuses(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    world.clock.set(at(T0 + 1800));
    let link = reset_link(&world, "alice@example.com").await;
    world.clock.set(at(T0 + 3599));
    let id = find(&world, "alice").await.expect("alice").id().get();
    let before = written(&world, id).await;
    let answer = confirm_while_held(&world, &database, id, link, |_| {
        world.clock.set(at(T0 + 3600));
    })
    .await;
    assert!(matches!(answer, PasswordReset::LinkNotValid), "{answer:?}");
    assert_eq!(written(&world, id).await, before, "nothing but the audit");
    assert_eq!(
        events_of(&world.audits().await, id),
        [
            AccountEvent::ActivationMailed,
            AccountEvent::ResetMailed,
            AccountEvent::ResetRefused
        ]
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Two confirmations of one link, both waiting for the account's lock (`PostgreSQL` and
/// `MySQL`): exactly one resets; the other finds the link spent and rolls back.
#[cfg(feature = "database-container-tests")]
pub(super) async fn two_confirmations_of_one_link_reset_once(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 6, "unchecked", "active").await;
    let link = reset_link(&world, "user6@example.com").await;
    let mut connections = independent_connections(&database, 3).await;
    let holder = connections.pop().expect("holder");
    let mut sessions = Vec::new();
    let mut tasks = Vec::new();
    for confirm_db in connections {
        let ready = ready_on(&confirm_db, &world.clock).await;
        let (confirming, _worker) = AccountFlows::new(
            flow_stores(&ready, &confirm_db, &world.second_factors),
            world.credentials.clone(),
            world.hooks.clone(),
            policy(PasswordSignIn::Enabled),
            world.mail_wakeup.clone(),
            world.tasks.clone(),
        );
        sessions.push(Session::of(&confirm_db).await.unwrap().expect("not SQLite"));
        tasks.push((confirming, confirm_db));
    }
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET updated_at = updated_at WHERE id = 6"
        ))
        .await
        .expect("hold the account");
    let handles: Vec<_> = tasks
        .into_iter()
        .enumerate()
        .map(|(index, (confirming, confirm_db))| {
            let link = link.clone();
            tokio::spawn(async move {
                let answer =
                    confirm_reset(&confirming, &link, &format!("new password {index}")).await;
                confirm_db.close().await.expect("close");
                answer
            })
        })
        .collect();
    let mut both = std::pin::pin!(async {
        let mut answers = Vec::new();
        for handle in handles {
            answers.push(handle.await.expect("task"));
        }
        answers
    });
    wait_for_lock_waiter(&world.db, &sessions, &mut both, "both confirmations wait").await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    let answers = both.await;
    assert_eq!(
        answers
            .iter()
            .filter(|answer| matches!(answer, PasswordReset::Reset(_)))
            .count(),
        1,
        "{answers:?}"
    );
    assert_eq!(
        account(&world, 6).await.session_version().value(),
        2,
        "bumped once"
    );
    assert_eq!(notices(&world).await.len(), 1, "one notice");
    assert_eq!(
        *world.hooks.0.credentials_removed.lock().expect("removed"),
        [AccountId::new(6)],
        "removed once"
    );
    holder.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
