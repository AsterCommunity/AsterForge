//! Changing your own password on an account with an active TOTP (#861): the change asks for what
//! a confirmation in place would, in the same request, so a session too old for a recent sign-in
//! changes it with the current password and a second factor.

use std::num::{NonZeroU32, NonZeroU64};

use aster_forge_auth::accounts::AccountLock;
use aster_forge_auth::flows::PasswordChange;
use aster_forge_auth::mfa::{MfaStoreError, SecondFactorBudget, SecondFactorOutcome};
use aster_forge_auth::sign_in::{FirstFactor, PasskeyVerification, ReverifyInput};
use aster_forge_cache::{GcraFallback, GcraLimitConfig, GcraLimiter, RedisEvictionPolicy};
use aster_forge_utils::reverse_dns::ReverseDns;

use super::access_review::totp_code;
use super::admin::{find_account, sessions};
use super::password::{CURRENT, NEW, change_by, change_with, client, proof, send, with_password};
use super::password_others::{pair, with_totp};
use super::reset::signs_in;
use super::*;
use aster_forge_auth::flows::PasswordChangeRequest;

/// The key `with_totp` imports.
const KEY: &[u8] = b"12345678901234567890";

/// A budget of `burst` attempts on the world's clock, which these tests never move past a refill.
async fn budget_of(world: &World, burst: u32) -> SecondFactorBudget {
    let limiter = GcraLimiter::new(
        Arc::new(MemoryCache::new(60, CacheMetrics::disabled())),
        RedisEvictionPolicy::RequireNoEviction,
        world.clock.clone() as Arc<dyn TimeSource>,
    )
    .await
    .expect("limiter");
    SecondFactorBudget::new(
        limiter,
        GcraLimitConfig::new(
            NonZeroU64::new(60).expect("seconds"),
            NonZeroU32::new(burst).expect("burst"),
        )
        .expect("limit"),
        ReverseDns::new("com.example.test.sensitive"),
        GcraFallback::Local,
    )
}

/// A TOTP account's session eleven minutes old: the password alone asks for the code (nothing
/// written, no attempt spent), a passkey with presence only too; a wrong code is refused and
/// takes its attempt of the budget the product's confirmations take, so once that is spent even
/// the right code is not checked (`Backoff`); the password with the right code changes it.
pub(super) async fn a_totp_account_changes_with_its_code(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 60, "proven", "active").await;
    with_password(&world, 60).await;
    with_totp(&world, 60).await;
    let sessions = sessions(&world).await;
    let this = pair(&world, &sessions, 60).await;
    let asked = proof(&sessions, &this.access_token).await;
    let (flows, _worker) = world.flows();
    let now = T0 + 11 * 60;
    world.clock.set(at(now));
    // One attempt: the refusals before the wrong code spend none of it.
    let budget = budget_of(&world, 1).await;
    assert!(matches!(
        change_by(&flows, &sessions, &asked, CURRENT, NEW).await,
        PasswordChange::SecondFactorNeeded
    ));
    let present = FirstFactor::passkey(
        &find_account(&world, 60).await,
        PasskeyVerification::PresenceOnly,
    );
    assert!(matches!(
        change_with(
            &flows,
            &sessions,
            &asked,
            ReverifyInput::FirstFactor(&present),
            &budget
        )
        .await,
        PasswordChange::SecondFactorNeeded
    ));
    let wrong = if totp_code(KEY, now) == "000000" {
        "000001"
    } else {
        "000000"
    };
    assert!(matches!(
        change_with(
            &flows,
            &sessions,
            &asked,
            ReverifyInput::Totp(wrong),
            &budget
        )
        .await,
        PasswordChange::WrongSecondFactor
    ));
    let right = totp_code(KEY, now);
    assert!(matches!(
        change_with(
            &flows,
            &sessions,
            &asked,
            ReverifyInput::Totp(&right),
            &budget
        )
        .await,
        PasswordChange::Backoff { .. }
    ));
    assert!(signs_in(&world, "user60", CURRENT).await, "nothing written");
    let budget = budget_of(&world, 1).await;
    assert!(matches!(
        change_with(
            &flows,
            &sessions,
            &asked,
            ReverifyInput::Totp(&right),
            &budget
        )
        .await,
        PasswordChange::Changed(_)
    ));
    assert!(signs_in(&world, "user60", NEW).await, "the new password");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A passkey with user verification is the TOTP account's second factor, as in a confirmation;
/// another account's passkey is not. An account without TOTP changes it with the password alone:
/// a second factor given anyway is not read, and takes no attempt of the budget.
pub(super) async fn a_verifying_passkey_is_the_second_factor(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 62, "proven", "active").await;
    seed(&world.db, 63, "proven", "active").await;
    with_password(&world, 62).await;
    with_totp(&world, 62).await;
    let sessions = sessions(&world).await;
    let this = pair(&world, &sessions, 62).await;
    let asked = proof(&sessions, &this.access_token).await;
    let (flows, _worker) = world.flows();
    world.clock.set(at(T0 + 11 * 60));
    let budget = budget_of(&world, 5).await;
    let others = FirstFactor::passkey(
        &find_account(&world, 63).await,
        PasskeyVerification::UserVerified,
    );
    assert!(matches!(
        change_with(
            &flows,
            &sessions,
            &asked,
            ReverifyInput::FirstFactor(&others),
            &budget
        )
        .await,
        PasswordChange::WrongSecondFactor
    ));
    let own = FirstFactor::passkey(
        &find_account(&world, 62).await,
        PasskeyVerification::UserVerified,
    );
    assert!(matches!(
        change_with(
            &flows,
            &sessions,
            &asked,
            ReverifyInput::FirstFactor(&own),
            &budget
        )
        .await,
        PasswordChange::Changed(_)
    ));
    assert!(signs_in(&world, "user62", NEW).await, "the new password");

    with_password(&world, 63).await;
    let other = pair(&world, &sessions, 63).await;
    let asked = proof(&sessions, &other.access_token).await;
    let one = budget_of(&world, 1).await;
    assert!(matches!(
        change_with(
            &flows,
            &sessions,
            &asked,
            ReverifyInput::Totp("000000"),
            &one
        )
        .await,
        PasswordChange::Changed(_)
    ));
    let mfa = super::admin::mfa(&world);
    let accounts = world.accounts.clone();
    let attempt = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AccountLock::Held(held) = accounts.lock(auth, AccountId::new(63)).await? else {
            panic!("live");
        };
        Ok::<_, MfaStoreError>(mfa.confirm_totp_in(held, &one, "000000").await?.1)
    })
    .await
    .expect("attempt");
    assert!(
        !matches!(attempt, SecondFactorOutcome::Limited { .. }),
        "the budget's one attempt is still there"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An account without a password and with an active TOTP sets its first password in a recent
/// session: the code is its second factor, as for a change; without it the answer is
/// `SecondFactorNeeded`, nothing written, no attempt spent; the code and the session set it.
pub(super) async fn a_passwordless_totp_account_sets_its_first_password(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 64, "proven", "active").await;
    with_totp(&world, 64).await;
    let sessions = sessions(&world).await;
    let this = pair(&world, &sessions, 64).await;
    let asked = proof(&sessions, &this.access_token).await;
    let (flows, _worker) = world.flows();
    let now = T0;
    let budget = budget_of(&world, 1).await;
    assert!(matches!(
        send(
            &flows,
            &sessions,
            PasswordChangeRequest {
                proof: &asked,
                current: None,
                new: NEW,
                source: client("192.0.2.1"),
                second_factor: None,
                budget: &budget,
            }
        )
        .await,
        PasswordChange::SecondFactorNeeded
    ));
    let code = totp_code(KEY, now);
    assert!(matches!(
        send(
            &flows,
            &sessions,
            PasswordChangeRequest {
                proof: &asked,
                current: None,
                new: NEW,
                source: client("192.0.2.1"),
                second_factor: Some(ReverifyInput::Totp(&code)),
                budget: &budget,
            }
        )
        .await,
        PasswordChange::Changed(_)
    ));
    assert!(signs_in(&world, "user64", NEW).await, "the new password");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
