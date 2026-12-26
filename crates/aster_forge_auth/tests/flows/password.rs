//! Changing your own password (K5f, 47 2026-12-10): the session that changes it goes on, every
//! other ends, the reset links end, the notice and the audit are written, and every refusal
//! writes nothing.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::credentials::DEFAULT_MAX_PASSWORD_BYTES;
use aster_forge_auth::flows::{AdminOutcome, PasswordChange, PasswordChangeRequest, PasswordReset};
use aster_forge_auth::sessions::{PasswordChangeProof, SessionProof, Sessions};
use aster_forge_auth::tokens::Restriction;
#[cfg(feature = "mfa")]
use aster_forge_auth::{mfa::SecondFactorBudget, sign_in::ReverifyInput};

use super::admin::{LIFETIMES, administer, find_account, notices, sessions, sign_in};
use super::reset::{confirm_reset, reset_link, signs_in};
use super::*;

/// `value` as a request's resolved client address (no trusted proxies: the peer is the client),
/// for every flow test.
pub(super) fn client(value: &str) -> aster_forge_utils::net::ClientAddress {
    aster_forge_utils::net::TrustedProxies::default().client_address(value.parse().unwrap(), [])
}

pub(super) const CURRENT: &str = "the current password";
pub(super) const NEW: &str = "a brand new password";

/// Gives `id` the password [`CURRENT`].
pub(super) async fn with_password(world: &World, id: i64) {
    let hash = hasher().hash_password(CURRENT).await.expect("hash");
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET password_hash = '{}' WHERE id = {id}",
            hash.as_str()
        ))
        .await
        .expect("password");
}

/// The proof of the live session of `token`, as a product builds it per request.
pub(super) async fn proof(sessions: &Sessions, token: &str) -> PasswordChangeProof {
    let live = sessions
        .live(token)
        .await
        .expect("live")
        .expect("a live session");
    PasswordChangeProof::new(&live).expect("may change its password")
}

/// Changes the password from the session of `token`, with `current` and `new`.
pub(super) async fn change(
    flows: &AccountFlows<Hooks>,
    sessions: &Sessions,
    token: &str,
    current: &str,
    new: &str,
) -> PasswordChange {
    change_by(flows, sessions, &proof(sessions, token).await, current, new).await
}

/// Sets the first password of an account that has none from the session of `token`, with `new`.
pub(super) async fn set_first(
    flows: &AccountFlows<Hooks>,
    sessions: &Sessions,
    token: &str,
    new: &str,
) -> PasswordChange {
    set_first_by(flows, sessions, &proof(sessions, token).await, new).await
}

/// [`set_first`] from the session `proof` proves.
pub(super) async fn set_first_by(
    flows: &AccountFlows<Hooks>,
    sessions: &Sessions,
    proof: &PasswordChangeProof,
    new: &str,
) -> PasswordChange {
    #[cfg(feature = "mfa")]
    let budget = roomy_budget().await;
    send(
        flows,
        sessions,
        PasswordChangeRequest {
            proof,
            current: None,
            new,
            source: client("192.0.2.1"),
            #[cfg(feature = "mfa")]
            second_factor: None,
            #[cfg(feature = "mfa")]
            budget: &budget,
        },
    )
    .await
}

/// Changes the password from the session `proof` proves, with `current` and `new` and no second
/// factor.
pub(super) async fn change_by(
    flows: &AccountFlows<Hooks>,
    sessions: &Sessions,
    proof: &PasswordChangeProof,
    current: &str,
    new: &str,
) -> PasswordChange {
    #[cfg(feature = "mfa")]
    let budget = roomy_budget().await;
    send(
        flows,
        sessions,
        PasswordChangeRequest {
            proof,
            current: Some(current),
            new,
            source: client("192.0.2.1"),
            #[cfg(feature = "mfa")]
            second_factor: None,
            #[cfg(feature = "mfa")]
            budget: &budget,
        },
    )
    .await
}

/// [`change_by`] with a second factor, taking its attempts of `budget`.
#[cfg(feature = "mfa")]
pub(super) async fn change_with(
    flows: &AccountFlows<Hooks>,
    sessions: &Sessions,
    proof: &PasswordChangeProof,
    second_factor: ReverifyInput<'_>,
    budget: &SecondFactorBudget,
) -> PasswordChange {
    send(
        flows,
        sessions,
        PasswordChangeRequest {
            proof,
            current: Some(CURRENT),
            new: NEW,
            source: client("192.0.2.1"),
            second_factor: Some(second_factor),
            budget,
        },
    )
    .await
}

pub(super) async fn send(
    flows: &AccountFlows<Hooks>,
    sessions: &Sessions,
    request: PasswordChangeRequest<'_>,
) -> PasswordChange {
    flows
        .change_password(sessions, request, LIFETIMES, &"change")
        .await
        .expect("change")
}

/// A budget no change here empties, on the system clock.
#[cfg(feature = "mfa")]
async fn roomy_budget() -> SecondFactorBudget {
    let limiter = aster_forge_cache::GcraLimiter::new(
        Arc::new(MemoryCache::new(60, CacheMetrics::disabled())),
        aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
        Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .expect("limiter");
    SecondFactorBudget::new(
        limiter,
        aster_forge_cache::GcraLimitConfig::new(
            std::num::NonZeroU64::MIN,
            std::num::NonZeroU32::new(1_000).expect("burst"),
        )
        .expect("limit"),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.change"),
        aster_forge_cache::GcraFallback::Local,
    )
}

/// A link of another purpose (an email change awaiting confirmation), written as the
/// verification store writes one: a password change leaves it.
async fn other_link(world: &World, id: i64) {
    let backend = world.db.get_database_backend();
    let marks = (1..=8)
        .map(|index| match backend {
            DatabaseBackend::Postgres => format!("${index}"),
            _ => "?".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let values: [Value; 8] = [
        format!("account:{id}").into(),
        "com.example.email_change".into(),
        "link".into(),
        "0".repeat(64).into(),
        "issue-1".into(),
        at(T0).into(),
        at(T0 + 3600).into(),
        3_i16.into(),
    ];
    world
        .db
        .execute_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "INSERT INTO aster_forge_auth_verification_tokens (subject, purpose, kind, \
                 token_hash, issue_id, issued_at, expires_at, attempts_left) VALUES ({marks})"
            ),
            values,
        ))
        .await
        .expect("another link");
}

async fn links_of(world: &World, id: i64) -> Vec<String> {
    world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!(
                "SELECT purpose FROM aster_forge_auth_verification_tokens \
                 WHERE subject = 'account:{id}' AND consumed_at IS NULL ORDER BY purpose"
            ),
        ))
        .await
        .expect("links")
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(0).expect("purpose"))
        .collect()
}

/// The change from one session: it goes on at the new version with a new pair (the old pair no
/// longer works), every other session ends, the password is the new one, the reset link issued
/// before is dead while another purpose's link stays, and the notice and the audit are written.
pub(super) async fn a_change_keeps_this_session_and_ends_the_rest(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 31, "proven", "active").await;
    with_password(&world, 31).await;
    let sessions = sessions(&world).await;
    let (this, _) = sign_in(&world, &sessions, 31).await;
    let (other, _) = sign_in(&world, &sessions, 31).await;
    let link = reset_link(&world, "user31@example.com").await;
    other_link(&world, 31).await;
    let (flows, _worker) = world.flows();
    let mut consumer = world.mail_wakeup.observe();
    let PasswordChange::Changed(issued) = change(&flows, &sessions, &this, CURRENT, NEW).await
    else {
        panic!("the password changes");
    };
    assert!(consumer.take(), "the notice woke the outbox consumer");
    let tokens = issued.into_tokens();
    let live = sessions
        .live(&tokens.access_token)
        .await
        .expect("live")
        .expect("this session goes on");
    let before = sessions.live(&this).await.expect("live");
    assert!(before.is_none(), "the old pair no longer works");
    assert!(
        sessions.live(&other).await.expect("live").is_none(),
        "the other session ended"
    );
    assert_eq!(live.restriction(), Restriction::None);
    assert_eq!(find_account(&world, 31).await.session_version().value(), 2);
    assert!(signs_in(&world, "user31", NEW).await);
    assert!(!signs_in(&world, "user31", CURRENT).await);
    assert!(matches!(
        confirm_reset(&flows, &link, "yet another password").await,
        PasswordReset::LinkNotValid
    ));
    assert_eq!(
        links_of(&world, 31).await,
        ["com.example.email_change"],
        "only the reset links ended"
    );
    assert_eq!(notices(&world, "password_changed").await, 1);
    let audits = world.audits().await;
    assert!(audits.contains(&(
        AccountEvent::PasswordChanged,
        AccountId::new(31),
        "change".to_owned()
    )));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The password changes again with the new pair: the carried-over session is a full one.
async fn changes_again(flows: &AccountFlows<Hooks>, sessions: &Sessions, token: &str) {
    assert!(matches!(
        change(flows, sessions, token, NEW, "a third password").await,
        PasswordChange::Changed(_)
    ));
}

/// A session restricted to a password change (an administrator required one) changes it and goes
/// on unrestricted.
pub(super) async fn a_restricted_session_goes_on_unrestricted(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 32, "proven", "active").await;
    with_password(&world, 32).await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        administer(
            &world,
            &flows,
            32,
            AdminChange::PasswordChange(PasswordChangeDue::Required)
        )
        .await
        .0,
        AdminOutcome::Done
    );
    let (token, restriction) = sign_in(&world, &sessions, 32).await;
    assert_eq!(restriction, Restriction::MustChangePassword);
    let PasswordChange::Changed(issued) = change(&flows, &sessions, &token, CURRENT, NEW).await
    else {
        panic!("the restricted session changes it");
    };
    let tokens = issued.into_tokens();
    let live = sessions
        .live(&tokens.access_token)
        .await
        .expect("live")
        .expect("goes on");
    assert_eq!(live.restriction(), Restriction::None);
    assert!(SessionProof::new(&live).is_ok(), "a full session now");
    assert!(!find_account(&world, 32).await.must_change_password());
    changes_again(&flows, &sessions, &tokens.access_token).await;
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Every refusal writes nothing: the same password, a wrong current one, a new one outside the
/// password policy (too long or too short).
pub(super) async fn a_refused_change_writes_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 33, "proven", "active").await;
    with_password(&world, 33).await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 33).await;
    let (flows, _worker) = world.flows();
    let too_long = "x".repeat(DEFAULT_MAX_PASSWORD_BYTES.get::<usize>() + 1);
    for (current, new, expected) in [
        (CURRENT, CURRENT, "same_password"),
        ("not the password", NEW, "wrong_password"),
        (CURRENT, too_long.as_str(), "password_rejected"),
        (CURRENT, "short", "password_rejected"),
        // The policy is checked before the current password: no Argon2, no backoff record.
        ("not the password", "short", "password_rejected"),
    ] {
        assert_eq!(
            change(&flows, &sessions, &token, current, new)
                .await
                .as_str(),
            expected
        );
    }
    assert_eq!(find_account(&world, 33).await.session_version().value(), 1);
    let revoked = world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT COUNT(*) FROM aster_forge_auth_sessions \
             WHERE account_id = 33 AND revoked_at IS NOT NULL",
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("count");
    assert_eq!(revoked, 0, "the session stays");
    assert!(
        signs_in(&world, "user33", CURRENT).await,
        "the password stays"
    );
    assert_eq!(notices(&world, "password_changed").await, 0);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A proof made before the account's sessions were ended (by an administrator, a reset or another
/// change) changes nothing: the lock finds the session at an older version.
pub(super) async fn a_change_after_sessions_ended_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 34, "proven", "active").await;
    with_password(&world, 34).await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 34).await;
    let asked = proof(&sessions, &token).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        administer(&world, &flows, 34, AdminChange::EndSessions)
            .await
            .0,
        AdminOutcome::Done
    );
    assert_eq!(
        change_by(&flows, &sessions, &asked, CURRENT, NEW)
            .await
            .as_str(),
        "sign_in_again"
    );
    assert!(
        signs_in(&world, "user34", CURRENT).await,
        "the password stays"
    );
    assert_eq!(notices(&world, "password_changed").await, 0);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An account without a password (one an external provider created) sets its first password from
/// a recent session with no current password: the password is the new one, this session goes on
/// at the new version, the notice and the audit are written, and the sign-in keeps its time.
pub(super) async fn a_passwordless_account_sets_its_first_password(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 41, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 41).await;
    assert!(!find_account(&world, 41).await.has_password());
    let (flows, _worker) = world.flows();
    let mut consumer = world.mail_wakeup.observe();
    let PasswordChange::Changed(issued) = set_first(&flows, &sessions, &token, NEW).await else {
        panic!("the first password is set");
    };
    assert!(consumer.take(), "the notice woke the outbox consumer");
    let tokens = issued.into_tokens();
    assert!(sessions.live(&token).await.expect("live").is_none());
    let live = sessions
        .live(&tokens.access_token)
        .await
        .expect("live")
        .expect("this session goes on");
    assert_eq!(live.restriction(), Restriction::None);
    assert!(!find_account(&world, 41).await.must_change_password());
    assert!(signs_in(&world, "user41", NEW).await);
    assert_eq!(notices(&world, "password_changed").await, 1);
    assert_eq!(
        live.recent_until(),
        Some(at(T0 + 600)),
        "the change records no sign-in"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The first password is proven by a recent sign-in: past the recent window it answers
/// `SignInAgain`, nothing written; a password given for a passwordless account is refused as
/// wrong; a passwordless account with `current: None` is not refused; and an account that has a
/// password answers `CurrentPasswordRequired` without one.
pub(super) async fn a_first_password_needs_a_recent_sign_in(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 42, "proven", "active").await;
    seed(&world.db, 43, "proven", "active").await;
    with_password(&world, 43).await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 42).await;
    let (token_set, _) = sign_in(&world, &sessions, 43).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        change_by(
            &flows,
            &sessions,
            &proof(&sessions, &token).await,
            "anything",
            NEW
        )
        .await
        .as_str(),
        "wrong_password",
        "a password given for a passwordless account"
    );
    assert_eq!(
        set_first(&flows, &sessions, &token_set, NEW).await.as_str(),
        "current_password_required",
        "an account with a password needs it"
    );
    assert_eq!(
        change_by(
            &flows,
            &sessions,
            &proof(&sessions, &token_set).await,
            CURRENT,
            NEW
        )
        .await
        .as_str(),
        "changed",
    );
    let stale = proof(&sessions, &token).await;
    world.clock.set(at(T0 + 11 * 60));
    assert_eq!(
        set_first_by(&flows, &sessions, &stale, NEW).await.as_str(),
        "sign_in_again",
        "a stale session sets no first password"
    );
    assert!(!find_account(&world, 42).await.has_password());
    assert_eq!(notices(&world, "password_changed").await, 1, "only 43's");
    assert!(!signs_in(&world, "user42", NEW).await);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A password set between the check before the lock and the lock itself (an administrator's
/// password, or a password reset that started a new passwordless account): the lock finds the
/// account has a password now, and a request that brought none answers `CurrentPasswordRequired`
/// instead of setting it again.
pub(super) async fn a_password_set_meanwhile_refuses_a_first_password(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 44, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 44).await;
    let asked = proof(&sessions, &token).await;
    let (flows, _worker) = world.flows();
    let scenario = Scenario::new();
    let before_lock = scenario.arm("password_change.before_lock").expect("arm");
    let change = {
        let flows = flows.clone();
        scenario.spawn("change", async move {
            set_first_by(&flows, &sessions, &asked, NEW).await
        })
    };
    let paused = before_lock
        .reached()
        .await
        .expect("the change is about to lock");
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET password_hash = 'set meanwhile' WHERE id = 44"
        ))
        .await
        .expect("a password set meanwhile");
    paused.release();
    assert_eq!(
        change.join().await.expect("change").as_str(),
        "current_password_required",
        "the lock sees the password the request did not bring"
    );
    assert_eq!(
        find_account(&world, 44).await.session_version().value(),
        1,
        "nothing written"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
