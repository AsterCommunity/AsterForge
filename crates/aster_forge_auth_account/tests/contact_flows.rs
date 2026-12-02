//! Contact verification and account recovery flows against an `SQLite`
//! product. Interleavings use `aster_forge_db`'s pause points.

mod support;

use aster_forge_auth_account::{
    AccountFlowPolicy, AccountMail, AccountSnapshot, AccountStatus, EmailChangeConfirmation,
    EmailChangeOutcome, NormalizedEmail,
};
use aster_forge_db::interleave::Scenario;
use aster_forge_db::transaction::with_transaction;
use aster_forge_db::verification::{Lifetime, VerificationCodePolicy};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use support::{Mail, Product, addr, cheap_hasher, product, product_with};

fn kinds(mails: &[Mail]) -> Vec<&str> {
    mails.iter().map(|mail| mail.kind.as_str()).collect()
}

// ---- types -------------------------------------------------------------

// Out-of-range lifetimes cannot be built (`Lifetime`, tested in
// `aster_forge_db`), so every `AccountFlowPolicy` is valid.

#[test]
fn mail_debug_hides_secrets_and_addresses() {
    let alice = addr("alice@example.com");
    let mail = AccountMail::PasswordReset {
        to: &alice,
        secret: "raw-secret",
    };
    let debug = format!("{mail:?}");
    assert!(!debug.contains("raw-secret") && !debug.contains("alice"));
    assert_eq!(mail.to().as_str(), "alice@example.com");
    assert_eq!(mail.kind(), "password_reset");
}

// ---- activation ----------------------------------------------------------

async fn register(product: &Product, id: i64, email: &str) {
    product.add_account(id, email, false, true).await;
    let snapshot = AccountSnapshot {
        id,
        email: addr(email),
        status: AccountStatus::EmailUnconfirmed,
    };
    with_transaction(&product.db, async |txn| {
        product.flows.send_activation(txn, &snapshot).await
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn activation_links_confirm_once_and_mark_the_address_confirmed() {
    let p = product().await;
    register(&p, 1, "alice@example.com").await;
    let mails = p.mails().await;
    assert_eq!(kinds(&mails), ["activation"]);
    assert_eq!(mails[0].to, "alice@example.com");
    let secret = p.last_secret("activation").await;
    assert_eq!(p.flows.confirm_activation(&secret).await.unwrap(), Some(1));
    assert!(p.account(1).await.unwrap().1);
    assert_eq!(p.flows.confirm_activation(&secret).await.unwrap(), None);
    // A reset link is not an activation link, and vice versa.
    assert_eq!(p.flows.confirm_activation("unknown").await.unwrap(), None);
}

#[tokio::test]
async fn activation_resend_is_deferred_uniform_and_cooled_down_per_address() {
    let p = product().await;
    register(&p, 1, "alice@example.com").await;
    p.add_account(2, "verified@example.com", true, true).await;
    p.add_account(3, "disabled@example.com", false, false).await;

    // The request path validates, normalizes and returns: no port is
    // touched, whatever the address.
    let calls = p.port_calls();
    let requests: Vec<_> = [
        "alice@example.com",
        "verified@example.com",
        "disabled@example.com",
        "nobody@example.com",
    ]
    .into_iter()
    .map(|email| p.flows.request_activation(addr(email)))
    .collect();
    assert_eq!(
        p.port_calls(),
        calls,
        "no account-dependent work before responding"
    );
    // A malformed address is refused at the boundary, before any request.
    assert!(NormalizedEmail::parse("not an address").is_err());

    // Registration started alice's cooldown: the resend within it sends nothing.
    for request in requests {
        request.run().await.unwrap();
    }
    assert_eq!(kinds(&p.mails().await), ["activation"]);

    // Cooldown boundaries: one second before the end, exactly at it.
    p.clock.advance(59);
    p.flows
        .request_activation(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    assert_eq!(p.mails().await.len(), 1);
    p.clock.advance(1);
    p.flows
        .request_activation(addr(" Alice@Example.COM "))
        .run()
        .await
        .unwrap();
    assert_eq!(kinds(&p.mails().await), ["activation", "activation"]);

    // The resend superseded the registration link.
    let mails = p.mails().await;
    let first = mails[0].secret.clone().unwrap();
    let second = mails[1].secret.clone().unwrap();
    assert_eq!(p.flows.confirm_activation(&first).await.unwrap(), None);
    assert_eq!(p.flows.confirm_activation(&second).await.unwrap(), Some(1));

    // Verified, disabled and unknown addresses never got a mail.
    assert!(
        p.mails()
            .await
            .iter()
            .all(|mail| mail.to == "alice@example.com")
    );
}

#[tokio::test]
async fn activation_links_are_rejected_after_state_or_address_changes_without_being_consumed() {
    let p = product().await;
    register(&p, 1, "alice@example.com").await;
    let secret = p.last_secret("activation").await;

    p.set_active(1, false).await;
    assert_eq!(p.flows.confirm_activation(&secret).await.unwrap(), None);
    p.set_active(1, true).await;
    // Not consumed by the rejected attempt.
    assert_eq!(p.flows.confirm_activation(&secret).await.unwrap(), Some(1));

    register(&p, 2, "bob@example.com").await;
    let secret = p.last_secret("activation").await;
    p.set_email(2, "bobby@example.com", false).await;
    assert_eq!(
        p.flows.confirm_activation(&secret).await.unwrap(),
        None,
        "the link confirms the address it was sent to, nothing else"
    );
}

#[tokio::test]
async fn activation_links_expire_at_their_ttl() {
    let p = product().await;
    register(&p, 1, "alice@example.com").await;
    let secret = p.last_secret("activation").await;
    p.clock.advance(24 * 60 * 60);
    assert_eq!(p.flows.confirm_activation(&secret).await.unwrap(), None);
}

// ---- password reset ----------------------------------------------------------

#[tokio::test]
async fn password_reset_mails_only_eligible_accounts_and_answers_the_same() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.add_account(2, "pending@example.com", false, true).await;
    p.add_account(3, "disabled@example.com", true, false).await;
    for email in [
        "alice@example.com",
        "pending@example.com",
        "disabled@example.com",
        "nobody@example.com",
    ] {
        let calls = p.port_calls();
        let request = p.flows.request_password_reset(addr(email));
        assert_eq!(p.port_calls(), calls);
        assert_eq!(
            format!("{request:?}"),
            "DeferredRequest { request: Link(PasswordReset), .. }"
        );
        request.run().await.unwrap();
    }
    let mails = p.mails().await;
    assert_eq!(kinds(&mails), ["password_reset"]);
    assert_eq!(mails[0].to, "alice@example.com");
}

#[tokio::test]
async fn a_reset_sets_the_password_once_revokes_sessions_and_notifies() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.flows
        .request_password_reset(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    let secret = p.last_secret("password_reset").await;
    assert_eq!(
        p.flows
            .confirm_password_reset(&secret, "new password")
            .await
            .unwrap(),
        Some(1)
    );
    let (_, _, hash, revoked) = p.account(1).await.unwrap();
    let hash = hash.unwrap();
    let hasher = cheap_hasher();
    assert!(
        hasher
            .verify_password("new password", &hash)
            .await
            .unwrap()
            .is_valid
    );
    assert!(
        !hasher
            .verify_password("another", &hash)
            .await
            .unwrap()
            .is_valid
    );
    assert_eq!(revoked, 1);
    assert_eq!(
        kinds(&p.mails().await),
        ["password_reset", "password_changed"]
    );
    assert_eq!(
        p.flows
            .confirm_password_reset(&secret, "another")
            .await
            .unwrap(),
        None
    );
    assert_eq!(p.account(1).await.unwrap().3, 1, "replay changed nothing");
    // An activation link is not a reset link.
    assert_eq!(
        p.flows
            .confirm_password_reset("unknown", "x")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn reset_links_die_with_an_address_change_and_two_confirmations_have_one_winner() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.flows
        .request_password_reset(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    let secret = p.last_secret("password_reset").await;
    p.set_email(1, "alice2@example.com", true).await;
    assert_eq!(
        p.flows.confirm_password_reset(&secret, "pw").await.unwrap(),
        None
    );

    p.clock.advance(60);
    p.flows
        .request_password_reset(addr("alice2@example.com"))
        .run()
        .await
        .unwrap();
    let secret = p.last_secret("password_reset").await;
    let (first, second) = tokio::join!(
        p.flows.confirm_password_reset(&secret, "one"),
        p.flows.confirm_password_reset(&secret, "two"),
    );
    let winners = [first.unwrap(), second.unwrap()]
        .into_iter()
        .flatten()
        .count();
    assert_eq!(winners, 1);
    assert_eq!(p.account(1).await.unwrap().3, 1);
}

#[tokio::test]
async fn reset_cooldowns_are_per_address_and_end_exactly_at_the_period() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.add_account(2, "bob@example.com", true, true).await;
    for email in ["alice@example.com", "ALICE@example.com", "bob@example.com"] {
        p.flows
            .request_password_reset(addr(email))
            .run()
            .await
            .unwrap();
    }
    assert_eq!(p.mails().await.len(), 2, "alice once, bob once");
    p.clock.advance(59);
    p.flows
        .request_password_reset(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    assert_eq!(p.mails().await.len(), 2);
    p.clock.advance(1);
    p.flows
        .request_password_reset(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    assert_eq!(p.mails().await.len(), 3);
    // Unknown addresses are cooled down too, so the work is the same.
    p.flows
        .request_password_reset(addr("nobody@example.com"))
        .run()
        .await
        .unwrap();
    let cooldowns: i64 =
        p.db.query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM aster_forge_verification_cooldowns",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(cooldowns, 3);
}

/// Eligibility is decided on the locked row inside the deferred work: an
/// account disabled between the request and its work gets nothing.
#[tokio::test]
async fn eligibility_is_decided_by_the_deferred_work_not_the_request() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let request = p.flows.request_password_reset(addr("alice@example.com"));
    p.set_active(1, false).await;
    request.run().await.unwrap();
    assert_eq!(p.mails().await, []);
}

// ---- email change --------------------------------------------------------

async fn request_change(p: &Product, id: i64, email: &str) -> EmailChangeOutcome {
    p.flows
        .request_email_change(&id, addr(email))
        .await
        .unwrap()
}

#[tokio::test]
async fn an_email_change_is_confirmed_from_the_stored_target_and_notifies_the_old_address() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    assert_eq!(
        request_change(&p, 1, " New@Example.com ").await,
        EmailChangeOutcome::Requested
    );
    let mails = p.mails().await;
    assert_eq!(kinds(&mails), ["email_change_confirmation"]);
    assert_eq!(mails[0].to, "new@example.com");
    assert_eq!(
        p.flows.pending_email_change(&1).await.unwrap(),
        Some(addr("new@example.com"))
    );
    // Until confirmed, the account keeps its address.
    assert_eq!(p.account(1).await.unwrap().0, "alice@example.com");

    let secret = p.last_secret("email_change_confirmation").await;
    assert_eq!(
        p.flows.confirm_email_change(&secret).await.unwrap(),
        EmailChangeConfirmation::Changed {
            account: 1,
            previous_email: addr("alice@example.com"),
            new_email: addr("new@example.com"),
        }
    );
    assert_eq!(p.account(1).await.unwrap().0, "new@example.com");
    let mails = p.mails().await;
    assert_eq!(mails[1].kind, "email_changed");
    assert_eq!(mails[1].to, "alice@example.com");
    assert_eq!(
        p.flows.confirm_email_change(&secret).await.unwrap(),
        EmailChangeConfirmation::Invalid
    );
    assert_eq!(p.flows.pending_email_change(&1).await.unwrap(), None);
}

#[tokio::test]
async fn the_owner_gets_a_structured_cooldown_and_typed_outcomes() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.add_account(2, "pending@example.com", false, true).await;
    p.add_account(3, "disabled@example.com", true, false).await;
    assert!(NormalizedEmail::parse("nope").is_err());
    assert_eq!(
        request_change(&p, 1, "ALICE@example.com").await,
        EmailChangeOutcome::SameAddress
    );
    for id in [2, 3, 99] {
        assert_eq!(
            request_change(&p, id, "x@example.com").await,
            EmailChangeOutcome::NotEligible
        );
    }
    assert_eq!(
        p.flows.resend_email_change(&1).await.unwrap(),
        EmailChangeOutcome::NothingPending
    );
    assert_eq!(
        request_change(&p, 1, "new@example.com").await,
        EmailChangeOutcome::Requested
    );
    p.clock.advance(1);
    assert_eq!(
        request_change(&p, 1, "other@example.com").await,
        EmailChangeOutcome::CoolingDown {
            retry_after_seconds: 59
        }
    );
    p.clock.advance(58);
    assert_eq!(
        p.flows.resend_email_change(&1).await.unwrap(),
        EmailChangeOutcome::CoolingDown {
            retry_after_seconds: 1
        },
        "start and resend share the cooldown"
    );
    p.clock.advance(1);
    assert_eq!(
        p.flows.resend_email_change(&1).await.unwrap(),
        EmailChangeOutcome::Requested
    );
    let mails = p.mails().await;
    assert_eq!(mails.len(), 2);
    assert!(mails.iter().all(|mail| mail.to == "new@example.com"));
    // The resend superseded the first link.
    assert_eq!(
        p.flows
            .confirm_email_change(mails[0].secret.as_deref().unwrap())
            .await
            .unwrap(),
        EmailChangeConfirmation::Invalid
    );
}

/// Only a confirmed address owns it: a confirmed owner's address gets a
/// notice (never a link) while the requester sees the same outcome; an
/// unconfirmed registration owns nothing, so a link goes out, and the unique
/// constraint decides at confirmation.
#[tokio::test]
async fn confirmed_addresses_get_a_notice_and_unconfirmed_ones_own_nothing() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.add_account(2, "bob@example.com", true, true).await;
    p.add_account(3, "squatter@example.com", false, true).await;

    assert_eq!(
        request_change(&p, 1, "bob@example.com").await,
        EmailChangeOutcome::Requested
    );
    let mails = p.mails().await;
    assert_eq!(kinds(&mails), ["email_address_in_use"]);
    assert_eq!(mails[0].to, "bob@example.com");
    assert_eq!(mails[0].secret, None);
    // The requester sees the same pending change as for a free address, and
    // a resend behaves the same too (it re-sends the notice, never a link).
    assert_eq!(
        p.flows.pending_email_change(&1).await.unwrap(),
        Some(addr("bob@example.com"))
    );
    p.clock.advance(60);
    assert_eq!(
        p.flows.resend_email_change(&1).await.unwrap(),
        EmailChangeOutcome::Requested
    );
    assert_eq!(
        kinds(&p.mails().await),
        ["email_address_in_use", "email_address_in_use"]
    );

    p.clock.advance(60);
    assert_eq!(
        request_change(&p, 1, "squatter@example.com").await,
        EmailChangeOutcome::Requested
    );
    let secret = p.last_secret("email_change_confirmation").await;
    // A later request to an owned address supersedes the pending link.
    p.clock.advance(60);
    assert_eq!(
        request_change(&p, 1, "bob@example.com").await,
        EmailChangeOutcome::Requested
    );
    assert_eq!(
        p.flows.confirm_email_change(&secret).await.unwrap(),
        EmailChangeConfirmation::Invalid
    );

    p.clock.advance(60);
    assert_eq!(
        request_change(&p, 1, "squatter@example.com").await,
        EmailChangeOutcome::Requested
    );
    let secret = p.last_secret("email_change_confirmation").await;
    assert_eq!(
        p.flows.confirm_email_change(&secret).await.unwrap(),
        EmailChangeConfirmation::AddressTaken,
        "the product's unique constraint decides"
    );
    assert_eq!(p.account(1).await.unwrap().0, "alice@example.com");
    // The link was not consumed by the refused attempt.
    p.set_email(3, "moved@example.com", false).await;
    assert!(matches!(
        p.flows.confirm_email_change(&secret).await.unwrap(),
        EmailChangeConfirmation::Changed { .. }
    ));
}

#[tokio::test]
async fn a_cancelled_change_leaves_nothing_to_confirm() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let _ = request_change(&p, 1, "new@example.com").await;
    let secret = p.last_secret("email_change_confirmation").await;
    assert!(p.flows.cancel_email_change(&1).await.unwrap());
    assert!(!p.flows.cancel_email_change(&1).await.unwrap());
    assert_eq!(
        p.flows.confirm_email_change(&secret).await.unwrap(),
        EmailChangeConfirmation::Invalid
    );
}

/// Two accounts with pending changes to the same address: the first
/// confirmation pauses before its transaction, the second completes, and the
/// first then finds the address confirmed by another account.
#[tokio::test]
async fn racing_confirmations_of_one_address_have_one_winner() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.add_account(2, "bob@example.com", true, true).await;
    let _ = request_change(&p, 1, "shared@example.com").await;
    let alice_secret = p.last_secret("email_change_confirmation").await;
    let _ = request_change(&p, 2, "shared@example.com").await;
    let bob_secret = p.last_secret("email_change_confirmation").await;

    let scenario = Scenario::new();
    let before = scenario
        .arm("account_flows.email_change.before_confirm")
        .unwrap();
    let alice = scenario.spawn("alice", {
        let flows = p.flows.clone();
        async move { flows.confirm_email_change(&alice_secret).await.unwrap() }
    });
    let paused = before.reached().await.unwrap();
    before.pass(1);
    let bob = scenario
        .spawn("bob", {
            let flows = p.flows.clone();
            async move { flows.confirm_email_change(&bob_secret).await.unwrap() }
        })
        .join()
        .await
        .unwrap();
    paused.release();
    assert!(matches!(
        bob,
        EmailChangeConfirmation::Changed { account: 2, .. }
    ));
    assert_eq!(
        alice.join().await.unwrap(),
        EmailChangeConfirmation::AddressTaken
    );
    assert_eq!(p.account(1).await.unwrap().0, "alice@example.com");
    assert_eq!(p.account(2).await.unwrap().0, "shared@example.com");
    assert_eq!(
        p.flows
            .ports()
            .change_email_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the ownership re-check refused alice before the unique constraint"
    );
}

/// A registration that confirms the address between the link lookup and the
/// confirmation transaction wins; the change reserved nothing.
#[tokio::test]
async fn a_registration_racing_a_confirmation_wins_because_pending_reserves_nothing() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let _ = request_change(&p, 1, "new@example.com").await;
    let secret = p.last_secret("email_change_confirmation").await;

    let scenario = Scenario::new();
    let before = scenario
        .arm("account_flows.email_change.before_confirm")
        .unwrap();
    let confirm = scenario.spawn("confirm", {
        let flows = p.flows.clone();
        async move { flows.confirm_email_change(&secret).await.unwrap() }
    });
    let paused = before.reached().await.unwrap();
    p.add_account(2, "new@example.com", true, true).await;
    paused.release();
    assert_eq!(
        confirm.join().await.unwrap(),
        EmailChangeConfirmation::AddressTaken
    );
    assert_eq!(
        p.flows
            .ports()
            .change_email_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "refused by the ownership re-check, not the unique constraint"
    );
}

// ---- email codes ----------------------------------------------------------

#[tokio::test]
async fn email_codes_sign_in_once_and_only_for_their_address() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.add_account(2, "pending@example.com", false, true).await;
    for email in [
        "alice@example.com",
        "pending@example.com",
        "nobody@example.com",
    ] {
        p.flows.request_email_code(addr(email)).run().await.unwrap();
    }
    let mails = p.mails().await;
    assert_eq!(kinds(&mails), ["email_code"]);
    let code = mails[0].secret.clone().unwrap();
    assert_eq!(code.len(), 8);
    for (email, code_in) in [
        ("bob@example.com", code.as_str()),
        ("pending@example.com", code.as_str()),
    ] {
        assert_eq!(
            p.flows
                .verify_email_code(&addr(email), code_in)
                .await
                .unwrap(),
            None
        );
    }
    assert_eq!(
        p.flows
            .verify_email_code(&addr(" ALICE@example.com"), &code)
            .await
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        p.flows
            .verify_email_code(&addr("alice@example.com"), &code)
            .await
            .unwrap(),
        None,
        "single use"
    );
}

#[tokio::test]
async fn email_code_misses_are_committed_against_the_attempt_budget() {
    let policy = AccountFlowPolicy {
        email_code: VerificationCodePolicy::new(6, 3, Lifetime::from_secs(10 * 60)).unwrap(),
        ..AccountFlowPolicy::default()
    };
    let p = product_with(policy).await;
    p.add_account(1, "alice@example.com", true, true).await;
    for misses in [2, 3] {
        p.clock.advance(60);
        p.flows
            .request_email_code(addr("alice@example.com"))
            .run()
            .await
            .unwrap();
        let code = p.last_secret("email_code").await;
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for _ in 0..misses {
            assert_eq!(
                p.flows
                    .verify_email_code(&addr("alice@example.com"), wrong)
                    .await
                    .unwrap(),
                None
            );
        }
        assert_eq!(
            p.flows
                .verify_email_code(&addr("alice@example.com"), &code)
                .await
                .unwrap()
                .is_some(),
            misses < 3,
            "{misses} misses"
        );
    }
}

#[tokio::test]
async fn email_codes_expire_and_are_cooled_down_per_address() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.flows
        .request_email_code(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    p.flows
        .request_email_code(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    assert_eq!(p.mails().await.len(), 1, "cooled down");
    let code = p.last_secret("email_code").await;
    p.clock.advance(10 * 60);
    assert_eq!(
        p.flows
            .verify_email_code(&addr("alice@example.com"), &code)
            .await
            .unwrap(),
        None,
        "expired exactly at its TTL"
    );
    // A disabled account's code does not sign in.
    p.flows
        .request_email_code(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    let code = p.last_secret("email_code").await;
    p.set_active(1, false).await;
    assert_eq!(
        p.flows
            .verify_email_code(&addr("alice@example.com"), &code)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn a_failed_deferred_send_leaves_no_cooldown_behind() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.db.execute_unprepared("DROP TABLE mails").await.unwrap();
    assert!(
        p.flows
            .request_password_reset(addr("alice@example.com"))
            .run()
            .await
            .is_err()
    );
    p.db.execute_unprepared(
        "CREATE TABLE mails (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, \
         recipient TEXT NOT NULL, secret TEXT)",
    )
    .await
    .unwrap();
    p.flows
        .request_password_reset(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    assert_eq!(
        kinds(&p.mails().await),
        ["password_reset"],
        "no cooldown left behind"
    );
}

/// A link valid when it was looked up but expired while the confirmation
/// waited for the account lock is refused: expiry is judged after the lock.
#[tokio::test]
async fn links_expiring_during_the_lock_wait_are_refused() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.flows
        .request_password_reset(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    let secret = p.last_secret("password_reset").await;
    p.clock.advance(60 * 60 - 1);
    p.flows
        .ports()
        .lock_wait_seconds
        .store(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        p.flows.confirm_password_reset(&secret, "pw").await.unwrap(),
        None
    );
    assert_eq!(p.account(1).await.unwrap().3, 0, "nothing changed");
}

/// Links of one purpose never confirm another, and stay usable where they
/// belong.
#[tokio::test]
async fn links_are_refused_at_the_other_purposes_entry_point() {
    let p = product().await;
    register(&p, 1, "alice@example.com").await;
    let activation = p.last_secret("activation").await;
    p.add_account(2, "bob@example.com", true, true).await;
    p.flows
        .request_password_reset(addr("bob@example.com"))
        .run()
        .await
        .unwrap();
    let reset = p.last_secret("password_reset").await;
    assert_eq!(p.flows.confirm_activation(&reset).await.unwrap(), None);
    assert_eq!(
        p.flows
            .confirm_password_reset(&activation, "pw")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        p.flows.confirm_activation(&activation).await.unwrap(),
        Some(1)
    );
    assert_eq!(
        p.flows.confirm_password_reset(&reset, "pw").await.unwrap(),
        Some(2)
    );
}

/// A token issued after a long lock wait is valid for its full TTL from the
/// issue, not from before the wait.
#[tokio::test]
async fn deferred_tokens_live_their_ttl_from_after_the_lock_wait() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let request = p.flows.request_password_reset(addr("alice@example.com"));
    p.flows
        .ports()
        .lock_wait_seconds
        .store(60 * 60, std::sync::atomic::Ordering::SeqCst);
    request.run().await.unwrap();
    p.flows
        .ports()
        .lock_wait_seconds
        .store(0, std::sync::atomic::Ordering::SeqCst);
    let secret = p.last_secret("password_reset").await;
    assert_eq!(
        p.flows.confirm_password_reset(&secret, "pw").await.unwrap(),
        Some(1)
    );
}

/// A change requested from address A cannot be confirmed after the account
/// moved to B by other means, and the link is not consumed by the refusal.
#[tokio::test]
async fn an_email_change_is_bound_to_the_address_it_was_requested_from() {
    let p = product().await;
    p.add_account(1, "a@example.com", true, true).await;
    let _ = request_change(&p, 1, "c@example.com").await;
    let secret = p.last_secret("email_change_confirmation").await;
    p.set_email(1, "b@example.com", true).await;
    assert_eq!(
        p.flows.pending_email_change(&1).await.unwrap(),
        None,
        "a change that can no longer be confirmed is not shown"
    );
    assert_eq!(
        p.flows.confirm_email_change(&secret).await.unwrap(),
        EmailChangeConfirmation::Invalid
    );
    p.set_email(1, "a@example.com", true).await;
    assert_eq!(
        p.flows.pending_email_change(&1).await.unwrap(),
        Some(addr("c@example.com"))
    );
    assert!(matches!(
        p.flows.confirm_email_change(&secret).await.unwrap(),
        EmailChangeConfirmation::Changed { .. }
    ));
}

/// A correct code of an account that cannot sign in right now is not burnt;
/// it works once the account recovers. The code is bound to the address it
/// was sent to.
#[tokio::test]
async fn a_correct_code_is_kept_while_the_account_cannot_sign_in() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.flows
        .request_email_code(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    let code = p.last_secret("email_code").await;
    p.set_active(1, false).await;
    assert_eq!(
        p.flows
            .verify_email_code(&addr("alice@example.com"), &code)
            .await
            .unwrap(),
        None
    );
    p.set_active(1, true).await;
    // The account's address moved: the code was sent to the old one.
    p.set_email(1, "alice2@example.com", true).await;
    assert_eq!(
        p.flows
            .verify_email_code(&addr("alice2@example.com"), &code)
            .await
            .unwrap(),
        None
    );
    p.set_email(1, "alice@example.com", true).await;
    assert_eq!(
        p.flows
            .verify_email_code(&addr("alice@example.com"), &code)
            .await
            .unwrap(),
        Some(1)
    );
}

#[tokio::test]
async fn cancelling_reports_only_a_live_pending_change() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let _ = request_change(&p, 1, "new@example.com").await;
    p.clock.advance(24 * 60 * 60);
    assert!(
        !p.flows.cancel_email_change(&1).await.unwrap(),
        "an expired change was not pending"
    );
}

/// A resend never rebinds a change to an address the account moved to since
/// the request: the stale change is withdrawn and must be requested again.
#[tokio::test]
async fn a_resend_does_not_rebind_a_change_from_an_old_address() {
    let p = product().await;
    p.add_account(1, "a@example.com", true, true).await;
    let _ = request_change(&p, 1, "b@example.com").await;
    p.set_email(1, "c@example.com", true).await;
    p.clock.advance(60);
    assert_eq!(
        p.flows.resend_email_change(&1).await.unwrap(),
        EmailChangeOutcome::NothingPending
    );
    assert_eq!(p.flows.pending_email_change(&1).await.unwrap(), None);
    assert_eq!(p.mails().await.len(), 1, "no new link went out");
}

/// Checking a code costs the same port work for an unknown address as for a
/// known one, and the check itself is keyed by the address either way.
#[tokio::test]
async fn code_checks_do_the_same_work_for_known_and_unknown_addresses() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.flows
        .request_email_code(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    let code = p.last_secret("email_code").await;
    // Well-formed codes of the issued length that differ from it (and from
    // each other), so both reach the account lookup and the code check.
    let wrong: Vec<String> = ["1", "2"]
        .iter()
        .map(|digit| {
            let candidate = digit.repeat(code.len());
            if candidate == code {
                "3".repeat(code.len())
            } else {
                candidate
            }
        })
        .collect();
    let mut deltas = Vec::new();
    for (email, wrong) in ["alice@example.com", "nobody@example.com"]
        .into_iter()
        .zip(&wrong)
    {
        let before = p.port_calls();
        assert_eq!(
            p.flows
                .verify_email_code(&addr(email), wrong)
                .await
                .unwrap(),
            None
        );
        deltas.push(p.port_calls() - before);
    }
    assert_eq!(deltas, [1, 1], "one account lookup each");
    assert_eq!(
        p.flows
            .verify_email_code(&addr("alice@example.com"), &code)
            .await
            .unwrap(),
        Some(1)
    );
}

/// Anonymous requests lock the account before they start the cooldown, the
/// order of the registration transaction (account row, then the activation
/// cooldown) and of the email change: on `InnoDB` the opposite order lets a
/// resend and an uncommitted registration of one address wait on each other.
#[tokio::test]
async fn anonymous_requests_lock_the_account_before_the_cooldown() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.flows
        .request_password_reset(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    p.flows
        .request_email_code(addr("nobody@example.com"))
        .run()
        .await
        .unwrap();
    assert_eq!(
        *p.flows.ports().cooldowns_at_account_lock.lock().unwrap(),
        [0, 1],
        "no cooldown row of the request yet when its account lock was taken"
    );
    assert_eq!(kinds(&p.mails().await), ["password_reset"]);
}

/// A cooldown starts after the account lock wait: a request that waited
/// still keeps the next one out for the full period after its mail.
#[tokio::test]
async fn a_cooldown_covers_its_period_after_a_lock_wait() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    let ports = p.flows.ports();
    ports
        .lock_wait_seconds
        .store(70, std::sync::atomic::Ordering::SeqCst);
    p.flows
        .request_password_reset(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    ports
        .lock_wait_seconds
        .store(0, std::sync::atomic::Ordering::SeqCst);
    p.clock.advance(1);
    p.flows
        .request_password_reset(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    assert_eq!(kinds(&p.mails().await), ["password_reset"]);
    p.clock.advance(59);
    p.flows
        .request_password_reset(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    assert_eq!(
        kinds(&p.mails().await),
        ["password_reset", "password_reset"]
    );
}

/// An email-change link lives its TTL from after the ownership lookup.
#[tokio::test]
async fn an_email_change_link_lives_its_ttl_from_after_the_owner_lookup() {
    let p = product_with(AccountFlowPolicy {
        email_change_ttl: Lifetime::from_secs(1),
        ..AccountFlowPolicy::default()
    })
    .await;
    p.add_account(1, "alice@example.com", true, true).await;
    let ports = p.flows.ports();
    ports
        .owner_lookup_seconds
        .store(2, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        request_change(&p, 1, "new@example.com").await,
        EmailChangeOutcome::Requested
    );
    ports
        .owner_lookup_seconds
        .store(0, std::sync::atomic::Ordering::SeqCst);
    let secret = p.last_secret("email_change_confirmation").await;
    assert!(matches!(
        p.flows.confirm_email_change(&secret).await.unwrap(),
        EmailChangeConfirmation::Changed { account: 1, .. }
    ));
}

/// A sign-in code belongs to the account it was issued for: once the
/// address belongs to another account, the code signs nobody in.
#[tokio::test]
async fn a_code_does_not_follow_its_address_to_another_account() {
    let p = product().await;
    p.add_account(1, "alice@example.com", true, true).await;
    p.flows
        .request_email_code(addr("alice@example.com"))
        .run()
        .await
        .unwrap();
    let code = p.last_secret("email_code").await;
    p.set_email(1, "alice-old@example.com", true).await;
    p.add_account(2, "alice@example.com", true, true).await;
    assert_eq!(
        p.flows
            .verify_email_code(&addr("alice@example.com"), &code)
            .await
            .unwrap(),
        None
    );
}

/// Two confirmations of one issue that both found the link before either
/// consumed it: exactly one succeeds, for activation links, email-change
/// links and sign-in codes.
#[tokio::test]
async fn concurrent_confirmations_of_one_issue_have_one_winner() {
    let p = product().await;
    register(&p, 1, "alice@example.com").await;
    let secret = p.last_secret("activation").await;
    let scenario = Scenario::new();
    let before = scenario.arm("account_flows.link.before_confirm").unwrap();
    let first = scenario.spawn("first", {
        let flows = p.flows.clone();
        let secret = secret.clone();
        async move { flows.confirm_activation(&secret).await.unwrap() }
    });
    let paused = before.reached().await.unwrap();
    before.pass(1);
    let second = scenario
        .spawn("second", {
            let flows = p.flows.clone();
            async move { flows.confirm_activation(&secret).await.unwrap() }
        })
        .join()
        .await
        .unwrap();
    paused.release();
    assert_eq!(second, Some(1));
    assert_eq!(first.join().await.unwrap(), None);

    let _ = request_change(&p, 1, "new@example.com").await;
    let secret = p.last_secret("email_change_confirmation").await;
    let scenario = Scenario::new();
    let before = scenario
        .arm("account_flows.email_change.before_confirm")
        .unwrap();
    let first = scenario.spawn("first", {
        let flows = p.flows.clone();
        let secret = secret.clone();
        async move { flows.confirm_email_change(&secret).await.unwrap() }
    });
    let paused = before.reached().await.unwrap();
    before.pass(1);
    let second = scenario
        .spawn("second", {
            let flows = p.flows.clone();
            async move { flows.confirm_email_change(&secret).await.unwrap() }
        })
        .join()
        .await
        .unwrap();
    paused.release();
    assert!(matches!(
        second,
        EmailChangeConfirmation::Changed { account: 1, .. }
    ));
    assert_eq!(
        first.join().await.unwrap(),
        EmailChangeConfirmation::Invalid
    );

    p.flows
        .request_email_code(addr("new@example.com"))
        .run()
        .await
        .unwrap();
    let code = p.last_secret("email_code").await;
    let email = addr("new@example.com");
    let (first, second) = tokio::join!(
        p.flows.verify_email_code(&email, &code),
        p.flows.verify_email_code(&email, &code),
    );
    assert_eq!(
        [first.unwrap(), second.unwrap()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
        [1]
    );
}
