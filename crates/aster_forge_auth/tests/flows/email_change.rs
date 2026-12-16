//! Changing an account's address (K6, design §3.4): asked for in a session, confirmed by the link
//! mailed to the new address in a session of the same account; a taken address answers alike.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::EmailStanding;
use aster_forge_auth::flows::{
    EMAIL_CHANGE, EmailChangeCancel, EmailChangeConfirmation, EmailChangeRequest, PasswordReset,
};
use aster_forge_auth::sessions::{SessionProof, Sessions};
use aster_forge_auth::verification::VerificationPurpose;

use super::activation::last_link;
use super::admin::{find_account, notices, sessions, sign_in};
use super::reset::{confirm_reset, reset_link};
use super::*;

/// The proof of the live session of `token`.
pub(super) async fn proof_of(sessions: &Sessions, token: &str) -> SessionProof {
    let live = sessions
        .live(token)
        .await
        .expect("live")
        .expect("a live session");
    SessionProof::new(&live).expect("a full session")
}

/// A session of `id` and its proof.
pub(super) async fn signed_in(world: &World, sessions: &Sessions, id: i64) -> SessionProof {
    let (token, _) = sign_in(world, sessions, id).await;
    proof_of(sessions, &token).await
}

pub(super) async fn request(
    flows: &AccountFlows<Hooks>,
    proof: &SessionProof,
    address: &str,
) -> EmailChangeRequest {
    flows
        .request_email_change(proof, address, &REQUEST, &"change")
        .await
        .expect("request")
}

pub(super) async fn confirm(
    flows: &AccountFlows<Hooks>,
    link: &str,
    proof: &SessionProof,
) -> EmailChangeConfirmation {
    flows
        .confirm_email_change(link, proof, &"confirm")
        .await
        .expect("confirm")
}

/// The address `id`'s email change awaits confirmation for.
pub(super) async fn pending_of(world: &World, id: i64) -> Option<String> {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!("SELECT pending_email FROM {ACCOUNTS_TABLE} WHERE id = {id}"),
        ))
        .await
        .expect("query")
        .expect("a row")
        .try_get_by_index::<Option<String>>(0)
        .expect("pending")
}

/// How many email-change links of `id` are stored (live or spent).
pub(super) async fn change_links(world: &World, id: i64) -> i64 {
    links_of(world, id, &EMAIL_CHANGE).await
}

/// How many links of `purpose` for `id` are stored (live or spent).
pub(super) async fn links_of(world: &World, id: i64, purpose: &VerificationPurpose) -> i64 {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!(
                "SELECT COUNT(*) FROM aster_forge_auth_verification_tokens \
                 WHERE subject = 'account:{id}' AND purpose = '{}'",
                purpose.as_str()
            ),
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("count")
}

/// The addresses mails of `template` went to, oldest first.
pub(super) async fn sent_to(world: &World, template: &str) -> Vec<String> {
    world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!(
                "SELECT to_address FROM aster_forge_mail_outbox WHERE template_code = '{template}' \
                 ORDER BY id"
            ),
        ))
        .await
        .expect("query")
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("to"))
        .collect()
}

/// How many mails of any template are in the outbox.
async fn outbox_rows(world: &World) -> i64 {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT COUNT(*) FROM aster_forge_mail_outbox",
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("count")
}

/// A confirmed change: the link goes to the new address only; confirmed in the account's
/// session the address is the new one, proven, nothing pending, the session version unchanged,
/// the former address notified, a reset link to it dead, the change link spent.
pub(super) async fn a_change_is_confirmed_in_the_accounts_session(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 41, "proven", "active").await;
    let reset = reset_link(&world, "user41@example.com").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 41).await;
    let (flows, _worker) = world.flows();
    let mut consumer = world.mail_wakeup.observe();
    assert_eq!(
        request(&flows, &proof, "New41@Example.com").await,
        EmailChangeRequest::Sent
    );
    assert!(consumer.take(), "the link woke the outbox consumer");
    assert_eq!(
        pending_of(&world, 41).await.as_deref(),
        Some("new41@example.com")
    );
    assert_eq!(find_account(&world, 41).await.email(), "user41@example.com");
    let link = last_link(&world, "new41@example.com").await;
    assert_eq!(
        world.mails().await.last().expect("a mail").flow,
        MailFlow::EmailChange
    );
    assert_eq!(
        confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::Changed
    );
    let account = find_account(&world, 41).await;
    assert_eq!(account.email(), "new41@example.com");
    assert!(matches!(account.standing(), EmailStanding::Proven { .. }));
    assert_eq!(account.session_version().value(), 1, "no session ends");
    assert_eq!(pending_of(&world, 41).await, None);
    assert_eq!(
        sent_to(&world, "email_changed").await,
        ["user41@example.com"]
    );
    assert!(matches!(
        confirm_reset(&flows, &reset, "a new password").await,
        PasswordReset::LinkNotValid
    ));
    assert_eq!(
        confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::LinkNotValid,
        "spent"
    );
    let audits = world.audits().await;
    for event in [
        AccountEvent::EmailChangeRequested,
        AccountEvent::EmailChanged,
    ] {
        assert!(
            audits
                .iter()
                .any(|(audited, id, _)| *audited == event && id.get() == 41)
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Another account's address answers as a free one and writes as much (the pending address, a
/// link); its owner gets a notice that names no account, never the secret.
pub(super) async fn a_taken_address_answers_alike(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 42, "proven", "active").await;
    seed(&world.db, 43, "proven", "active").await;
    seed(&world.db, 58, "proven", "active").await;
    let sessions = sessions(&world).await;
    let taking = signed_in(&world, &sessions, 42).await;
    let freeing = signed_in(&world, &sessions, 58).await;
    let (flows, _worker) = world.flows();
    let before = written(&world).await;
    assert_eq!(
        request(&flows, &freeing, "free58@example.com").await,
        EmailChangeRequest::Sent
    );
    let after_free = written(&world).await;
    assert_eq!(
        request(&flows, &taking, "user43@example.com").await,
        EmailChangeRequest::Sent
    );
    let after_taken = written(&world).await;
    assert_eq!(
        after_free - before,
        after_taken - after_free,
        "the same rows of the same kinds, free or taken"
    );
    assert_eq!(
        pending_of(&world, 42).await.as_deref(),
        Some("user43@example.com")
    );
    assert!(
        world
            .mails()
            .await
            .iter()
            .all(|sent| sent.to != "user43@example.com"),
        "the secret is never mailed to the owner"
    );
    assert_eq!(
        sent_to(&world, "address_in_use").await,
        ["user43@example.com"]
    );
    assert_eq!(
        change_links(&world, 42).await,
        1,
        "a link, as for a free address"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// What a request writes, by kind: allowance slots and tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Written {
    slots: i64,
    tokens: i64,
}

impl std::ops::Sub for Written {
    type Output = Self;

    fn sub(self, earlier: Self) -> Self {
        Self {
            slots: self.slots - earlier.slots,
            tokens: self.tokens - earlier.tokens,
        }
    }
}

async fn written(world: &World) -> Written {
    let count = async |table: &str| {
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
    Written {
        slots: count("aster_forge_auth_verification_cooldowns").await,
        tokens: count("aster_forge_auth_verification_tokens").await,
    }
}

/// The owner's row locked by another transaction (`PostgreSQL` and `MySQL`): a request for its
/// address answers at once, as for a free address. Whether the address is taken is read without a
/// lock, so the time taken says nothing about it.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_held_owner_row_does_not_delay_a_request(backend: Backend) {
    use aster_forge_db::DbError;
    use aster_forge_db::transaction::with_transaction;
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 59, "proven", "active").await;
    seed(&world.db, 60, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 59).await;
    let (flows, _worker) = world.flows();
    let holder = independent_connections(&database, 1)
        .await
        .pop()
        .expect("holder");
    let (held, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let holding = tokio::spawn({
        let (held, release) = (held.clone(), release.clone());
        async move {
            with_transaction(&holder, async |txn| {
                txn.execute_sql(&format!(
                    "SELECT id FROM {ACCOUNTS_TABLE} WHERE id = 60 FOR UPDATE"
                ))
                .await
                .map_err(DbError::from)?;
                held.notify_one();
                release.notified().await;
                Ok::<_, DbError>(())
            })
            .await
            .expect("held");
            holder.close().await.expect("close");
        }
    });
    held.notified().await;
    let answered = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        flows.request_email_change(&proof, "user60@example.com", &REQUEST, &"change"),
    )
    .await;
    release.notify_one();
    holding.await.expect("holding");
    assert_eq!(
        answered
            .expect("no wait on the owner's row")
            .expect("request"),
        EmailChangeRequest::Sent
    );
    assert_eq!(
        sent_to(&world, "address_in_use").await,
        ["user60@example.com"]
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A new address needs a recent sign-in; the account's own unproven address gets a link to itself
/// at any sign-in age, and confirming it proves the address without changing it: `Proven`, the
/// proof audited, no `EmailChanged` audit and no notice (#865); its own proven address is nothing
/// to do.
pub(super) async fn a_new_address_needs_a_recent_sign_in(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 44, "unchecked", "active").await;
    seed(&world.db, 45, "proven", "active").await;
    let sessions = sessions(&world).await;
    let unproven = signed_in(&world, &sessions, 44).await;
    let proven = signed_in(&world, &sessions, 45).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        request(&flows, &proven, "user45@example.com").await,
        EmailChangeRequest::SameAddress
    );
    world.clock.set(at(T0 + 11 * 60));
    assert_eq!(
        request(&flows, &proven, "new45@example.com").await,
        EmailChangeRequest::SignInAgain,
        "a sign-in eleven minutes old"
    );
    assert_eq!(pending_of(&world, 45).await, None);
    assert_eq!(
        request(&flows, &unproven, "user44@example.com").await,
        EmailChangeRequest::Sent,
        "the own address, at any age"
    );
    let link = last_link(&world, "user44@example.com").await;
    let mailed = outbox_rows(&world).await;
    assert_eq!(
        confirm(&flows, &link, &unproven).await,
        EmailChangeConfirmation::Proven
    );
    let account = find_account(&world, 44).await;
    assert!(account.standing().is_proven());
    assert_eq!(account.email(), "user44@example.com");
    assert_eq!(pending_of(&world, 44).await, None);
    let audits = world.audits().await;
    let of_44 = |event| {
        audits
            .iter()
            .any(|(audited, id, _)| *audited == event && id.get() == 44)
    };
    assert!(
        of_44(AccountEvent::ProvenByEmailChange),
        "the proof is audited"
    );
    assert!(!of_44(AccountEvent::EmailChanged), "no change is audited");
    assert!(
        sent_to(&world, "email_changed").await.is_empty(),
        "no change notice"
    );
    assert_eq!(outbox_rows(&world).await, mailed, "nothing was mailed");
    assert_eq!(
        confirm(&flows, &link, &unproven).await,
        EmailChangeConfirmation::LinkNotValid,
        "spent"
    );
    assert_eq!(
        request(&flows, &proven, "not an address").await,
        EmailChangeRequest::InvalidAddress
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Only a session of the link's account confirms it; a newer request replaces the link; a
/// cancellation ends the pending change and its link.
pub(super) async fn only_the_accounts_session_confirms(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 46, "proven", "active").await;
    seed(&world.db, 47, "proven", "active").await;
    let sessions = sessions(&world).await;
    let owner = signed_in(&world, &sessions, 46).await;
    let other = signed_in(&world, &sessions, 47).await;
    let (flows, _worker) = world.flows_with(generous_policy());
    assert_eq!(
        request(&flows, &owner, "first46@example.com").await,
        EmailChangeRequest::Sent
    );
    let first = last_link(&world, "first46@example.com").await;
    // The other account asks for the same address: its pending address is the link's target.
    assert_eq!(
        request(&flows, &other, "first46@example.com").await,
        EmailChangeRequest::Sent
    );
    assert_eq!(
        confirm(&flows, &first, &other).await,
        EmailChangeConfirmation::LinkNotValid,
        "another account's session"
    );
    assert_eq!(
        request(&flows, &owner, "second46@example.com").await,
        EmailChangeRequest::Sent
    );
    let second = last_link(&world, "second46@example.com").await;
    assert_eq!(
        confirm(&flows, &first, &owner).await,
        EmailChangeConfirmation::LinkNotValid,
        "replaced by the newer request"
    );
    assert_eq!(
        flows
            .cancel_email_change(&owner, &"cancel")
            .await
            .expect("cancel"),
        EmailChangeCancel::Cancelled
    );
    assert_eq!(pending_of(&world, 46).await, None);
    assert_eq!(change_links(&world, 46).await, 0, "the link is gone");
    assert_eq!(
        confirm(&flows, &second, &owner).await,
        EmailChangeConfirmation::LinkNotValid,
        "cancelled"
    );
    assert_eq!(
        flows
            .cancel_email_change(&owner, &"cancel")
            .await
            .expect("cancel"),
        EmailChangeCancel::NothingPending
    );
    assert_eq!(
        flows
            .resend_email_change(&owner, &REQUEST, &"resend")
            .await
            .expect("resend"),
        EmailChangeRequest::NothingPending
    );
    assert_eq!(find_account(&world, 46).await.email(), "user46@example.com");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A policy whose links and notices are never limited in these tests.
pub(super) fn generous_policy() -> FlowPolicy {
    let mail = || {
        MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            LinkAllowances::new(allowance(&[(10, 3600)]), allowance(&[(10, 86_400)])),
        )
    };
    FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        PasswordSignIn::Enabled,
        MailPolicies {
            password_reset: mail(),
            activation: LinkAllowances::new(allowance(&[(10, 3600)]), allowance(&[(10, 86_400)])),
            email_change: mail(),
        },
        #[cfg(feature = "mfa")]
        email_codes(),
        allowance(&[(10, 3600)]),
        super::product_hooks::origins(),
    )
}

/// An address taken between the request and the confirmation spends the link and clears the
/// pending change: "choose another".
pub(super) async fn an_address_taken_meanwhile_spends_the_link(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 48, "proven", "active").await;
    seed(&world.db, 49, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 48).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        request(&flows, &proof, "new48@example.com").await,
        EmailChangeRequest::Sent
    );
    let link = last_link(&world, "new48@example.com").await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET email = 'new48@example.com' WHERE id = 49"
        ))
        .await
        .expect("taken meanwhile");
    assert_eq!(
        confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::ChooseAnother
    );
    assert_eq!(pending_of(&world, 48).await, None);
    assert_eq!(find_account(&world, 48).await.email(), "user48@example.com");
    assert_eq!(
        confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::LinkNotValid,
        "spent"
    );
    assert_eq!(notices(&world, "email_changed").await, 0);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Another transaction takes the new address after the confirmation's locking read and before its
/// write (`PostgreSQL` and `MySQL`): the confirmation answers "choose another" and, as when the
/// address was taken before it, the link is spent and nothing is pending, whichever path the
/// backend took (`PostgreSQL`: the unique index refuses the write, and the retry finds the row;
/// `MySQL`: the locking read waits for it).
#[cfg(feature = "database-container-tests")]
pub(super) async fn an_address_taken_during_the_confirmation_spends_the_link(backend: Backend) {
    use aster_forge_db::DbError;
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use aster_forge_db::transaction::with_transaction;
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 55, "proven", "active").await;
    seed(&world.db, 56, "proven", "active").await;
    let sessions = sessions(&world).await;
    let proof = signed_in(&world, &sessions, 55).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        request(&flows, &proof, "new55@example.com").await,
        EmailChangeRequest::Sent
    );
    let link = last_link(&world, "new55@example.com").await;
    let mut connections = independent_connections(&database, 2).await;
    let confirming = connections.pop().expect("confirming");
    let taking = connections.pop().expect("taking");
    let (held, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let holding = tokio::spawn({
        let (held, release) = (held.clone(), release.clone());
        async move {
            with_transaction(&taking, async |txn| {
                txn.execute_sql(&format!(
                    "UPDATE {ACCOUNTS_TABLE} SET email = 'new55@example.com' WHERE id = 56"
                ))
                .await
                .map_err(DbError::from)?;
                held.notify_one();
                release.notified().await;
                Ok::<_, DbError>(())
            })
            .await
            .expect("taken");
            taking.close().await.expect("close");
        }
    });
    held.notified().await;
    let session = Session::of(&confirming).await.unwrap().expect("not SQLite");
    let ready = ready_on(&confirming, &world.clock).await;
    let (on_confirming, _worker) = AccountFlows::new(
        flow_stores(&ready, &confirming, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
    );
    let mut task = tokio::spawn(async move {
        let answer = on_confirming
            .confirm_email_change(&link, &proof, &"confirm")
            .await;
        confirming.close().await.expect("close");
        (answer, link, proof)
    });
    wait_for_lock_waiter(&world.db, &[session], &mut task, "the confirmation waits").await;
    release.notify_one();
    holding.await.expect("holding");
    let (answer, link, proof) = task.await.expect("confirming");
    assert_eq!(
        answer.expect("an answer, not an error"),
        EmailChangeConfirmation::ChooseAnother
    );
    assert_eq!(pending_of(&world, 55).await, None);
    assert_eq!(find_account(&world, 55).await.email(), "user55@example.com");
    assert_eq!(
        confirm(&flows, &link, &proof).await,
        EmailChangeConfirmation::LinkNotValid,
        "spent"
    );
    assert_eq!(notices(&world, "email_changed").await, 0);
    world.db.close().await.expect("close");
    database.cleanup().await;
}
