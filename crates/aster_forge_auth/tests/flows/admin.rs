//! Administration (§3.7): every change under the administrator's lock, with the product's say,
//! the session version, the reset links, the notices and the audit.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::lifecycle::OtherWaysIn;
use std::num::NonZeroU32;
#[cfg(feature = "mfa")]
use std::num::NonZeroU64;
use std::pin::Pin;

use aster_forge_auth::accounts::AccountStoreError;
use aster_forge_auth::accounts::{AccountStatus, EmailStanding};
use aster_forge_auth::credentials::{
    NewPasswordError, NewPasswordHash, PasswordRejected, PasswordRuleViolation,
};
use aster_forge_auth::flows::{AdminOutcome, FlowError};
#[cfg(feature = "mfa")]
use aster_forge_auth::mfa::{RecoveryCodeCount, SecondFactorBudget};
use aster_forge_auth::sessions::{
    Actor, AdminLock, IssuedSession, PasswordChangeProof, Recency, SessionProof, SessionTokens,
    Sessions,
};
#[cfg(feature = "mfa")]
use aster_forge_auth::sign_in::SignInDecision;
use aster_forge_auth::sign_in::{FirstFactor, PasskeyVerification, SecondFactorInput, SignInLock};
use aster_forge_auth::tokens::{
    AuthTokenPair, JwtDomain, JwtKey, JwtLeeway, JwtVerifier, Restriction, TokenLifetime,
    TokenLifetimes,
};
#[cfg(feature = "mfa")]
use aster_forge_cache::{GcraFallback, GcraLimitConfig, GcraLimiter, RedisEvictionPolicy};
#[cfg(feature = "mfa")]
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_validation::identity::username::UsernamePolicy;

use super::reset::confirm_reset;
use super::*;

pub(super) const LIFETIMES: TokenLifetimes = TokenLifetimes {
    access: TokenLifetime::secs::<600>(),
    refresh: TokenLifetime::secs::<86_400>(),
};

/// The world's session store, its tokens verified at the world's clock.
pub(super) async fn sessions(world: &World) -> Sessions {
    let key = || JwtKey::hmac([9; 32]).expect("key");
    let domain = || JwtDomain::new("issuer", "web").expect("domain");
    let tokens = SessionTokens::new(JwtVerifier::new(
        key(),
        domain(),
        JwtLeeway::secs::<0>(),
        world.clock.clone() as Arc<dyn TimeSource>,
    ))
    .expect("tokens");
    Sessions::connect(&world.ready, tokens)
        .await
        .expect("sessions")
}

#[cfg(feature = "mfa")]
pub(super) async fn budget(world: &World) -> SecondFactorBudget {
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
            NonZeroU64::new(1).expect("seconds"),
            NonZeroU32::new(1_000).expect("burst"),
        )
        .expect("limit"),
        ReverseDns::new("com.example.test.admin"),
        GcraFallback::Local,
    )
}

/// The second-factor step as a product runs it: the test product's flows say whether email codes
/// are a second factor of the account, then the MFA store decides.
#[cfg(feature = "mfa")]
pub(super) async fn step<'t, P: aster_forge_auth::sign_in::SignInPurpose>(
    world: &World,
    store: &MfaStore,
    pending: aster_forge_auth::sign_in::PendingSignIn<'t, aster_forge_auth::stage::Account, P>,
    input: P::Input<'_>,
    budget: &SecondFactorBudget,
) -> Result<SignInDecision<'t, P>, aster_forge_auth::mfa::MfaStoreError> {
    let (flows, _worker) = world.flows();
    let email_codes = flows
        .email_codes_in(&pending, &"sign-in")
        .await
        .expect("email codes");
    store
        .second_factor_in(pending, input, budget, &email_codes)
        .await
}

#[cfg(feature = "mfa")]
pub(super) fn mfa(world: &World) -> MfaStore {
    MfaStore::connect(&world.ready, MfaSecretKeys::new(master())).expect("mfa")
}

/// Completes `pending`, which needs no code, through the world's second-factor step: the MFA
/// store with feature `mfa`, `NoSecondFactors` without (the products' two shapes).
pub(super) async fn complete<'t>(
    world: &World,
    pending: aster_forge_auth::sign_in::PendingSignIn<'t, aster_forge_auth::stage::Account>,
) -> aster_forge_auth::sessions::SignedIn<'t> {
    match &world.second_factors {
        #[cfg(feature = "mfa")]
        SecondFactors::Mfa(store) => {
            let budget = budget(world).await;
            let SignInDecision::Completed(signed_in) =
                step(world, store, pending, SecondFactorInput::None, &budget)
                    .await
                    .expect("second factor")
            else {
                panic!("no code is asked for");
            };
            signed_in
        }
        SecondFactors::None(steps) => steps
            .sign_in(pending, SecondFactorInput::None)
            .await
            .expect("second factor")
            .expect("signs in without a second factor"),
    }
}

/// Signs `id` in with a passkey (both factors): its access token, and the restriction.
/// The tokens of `issued`, which hands over account `id` with `restriction` (#821), the one its
/// access token's live session reads too.
pub(super) async fn handed_over(
    sessions: &Sessions,
    issued: IssuedSession,
    id: i64,
    restriction: Restriction,
) -> AuthTokenPair {
    assert_eq!(issued.account().id().get(), id);
    assert_eq!(issued.restriction(), restriction);
    let tokens = issued.into_tokens();
    let live = sessions.live(&tokens.access_token).await.expect("live");
    assert_eq!(live.map(|live| live.restriction()), Some(restriction));
    tokens
}

pub(super) async fn sign_in(world: &World, sessions: &Sessions, id: i64) -> (String, Restriction) {
    let account = find_account(world, id).await;
    let factor = FirstFactor::passkey(&account, PasskeyVerification::UserVerified);
    let accounts = world.accounts.clone();
    let issued = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("the account may sign in");
        };
        let signed_in = complete(world, pending).await;
        Ok::<_, AccountStoreError>(sessions.issue_in(signed_in, LIFETIMES).await?.1)
    })
    .await
    .expect("issue");
    let access_token = issued.into_tokens().access_token;
    let live = sessions
        .live(&access_token)
        .await
        .expect("live")
        .expect("a live session");
    (access_token, live.restriction())
}

pub(super) async fn find_account(world: &World, id: i64) -> Account {
    world
        .accounts
        .find_in(&world.db, AccountId::new(id))
        .await
        .expect("find")
        .expect("live")
}

/// Makes `change` to `target` from the server's command line, in its own transaction.
pub(super) async fn administer(
    world: &World,
    flows: &AccountFlows<Hooks>,
    target: i64,
    change: AdminChange<'_>,
) -> (AdminOutcome, bool) {
    administer_as(world, flows, &Actor::Offline, target, change).await
}

pub(super) async fn administer_as(
    world: &World,
    flows: &AccountFlows<Hooks>,
    actor: &Actor<'_>,
    target: i64,
    change: AdminChange<'_>,
) -> (AdminOutcome, bool) {
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AdminLock::Held(held) = accounts
            .lock_for_admin(auth, actor, AccountId::new(target), Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("the target is live and the actor signed in");
        };
        let done = flows.administer_in(held, &[change], &"admin").await?;
        Ok::<_, FlowError<HookFailed>>((done.outcome(), done.mailed()))
    })
    .await
    .expect("administer")
}

pub(super) fn admin_events(audits: &[(AccountEvent, AccountId, String)]) -> Vec<AccountEvent> {
    audits
        .iter()
        .map(|(event, _, _)| *event)
        .filter(|event| {
            matches!(
                event,
                AccountEvent::Administered(_) | AccountEvent::AdministrationRefused(_)
            )
        })
        .collect()
}

pub(super) async fn notices(world: &World, template: &str) -> usize {
    world
        .db
        .query_one_raw(Statement::from_sql_and_values(
            world.db.get_database_backend(),
            match world.db.get_database_backend() {
                DatabaseBackend::Postgres => {
                    "SELECT COUNT(*) FROM aster_forge_mail_outbox WHERE template_code = $1"
                }
                _ => "SELECT COUNT(*) FROM aster_forge_mail_outbox WHERE template_code = ?",
            },
            [template.into()],
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("count")
        .try_into()
        .expect("count")
}

/// "Must change password" (47, 2026-12-09): signed out everywhere, the next session restricted
/// to the change (a password-change proof takes it, a session proof does not), and no bearer
/// session for a launcher. Audited, no mail.
pub(super) async fn a_required_password_change_signs_out_everywhere(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 1, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (before, _) = sign_in(&world, &sessions, 1).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        administer(
            &world,
            &flows,
            1,
            AdminChange::PasswordChange(PasswordChangeDue::Required)
        )
        .await,
        (AdminOutcome::Done, false)
    );
    assert!(
        sessions.live(&before).await.expect("live").is_none(),
        "every session ended"
    );
    let account = find_account(&world, 1).await;
    assert!(account.must_change_password());
    assert_eq!(account.session_version().value(), 2);
    let (token, restriction) = sign_in(&world, &sessions, 1).await;
    assert_eq!(restriction, Restriction::MustChangePassword);
    let live = sessions.live(&token).await.expect("live").expect("live");
    assert!(SessionProof::new(&live).is_err(), "not a full session");
    assert!(PasswordChangeProof::new(&live).is_ok(), "the change works");
    assert_eq!(
        admin_events(&world.audits().await),
        [AccountEvent::Administered(
            AdminAction::RequirePasswordChange
        )]
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An administrator waives a due password change (47, #720), unconditionally, even right after a
/// temporary password: signed out everywhere, no change due, and the temporary password signs in
/// unrestricted. Audited as a waiver, no mail. With no change due: nothing to do, nothing written.
/// Boxed where it is built, so the backend entry that runs it after `contract` holds only the box.
pub(super) fn an_administrator_waives_a_password_change(
    backend: Backend,
) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        let (database, db) = backend.open().await;
        let world = world(db).await;
        seed(&world.db, 1, "proven", "active").await;
        let sessions = sessions(&world).await;
        let hash = temporary_password(&world).await;
        let (flows, _worker) = world.flows();
        let temporary = AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep);
        assert_eq!(
            administer(&world, &flows, 1, temporary).await,
            (AdminOutcome::Done, true)
        );
        let (before, restriction) = sign_in(&world, &sessions, 1).await;
        assert_eq!(restriction, Restriction::MustChangePassword);
        let waive = AdminChange::PasswordChange(PasswordChangeDue::Waived);
        assert_eq!(
            administer(&world, &flows, 1, waive).await,
            (AdminOutcome::Done, false)
        );
        assert!(
            sessions.live(&before).await.expect("live").is_none(),
            "every session ended"
        );
        let account = find_account(&world, 1).await;
        assert!(account.has_password() && !account.must_change_password());
        assert_eq!(account.session_version().value(), 3);
        assert!(
            super::reset::signs_in(&world, "user1", "temporary one").await,
            "the temporary password stays"
        );
        let (_, restriction) = sign_in(&world, &sessions, 1).await;
        assert_eq!(restriction, Restriction::None, "no change due");
        // Nothing due now: nothing to do, nothing written, nothing audited.
        assert_eq!(
            administer(&world, &flows, 1, waive).await,
            (AdminOutcome::NothingToDo, false)
        );
        assert_eq!(find_account(&world, 1).await.session_version().value(), 3);
        assert_eq!(
            admin_events(&world.audits().await),
            [
                AccountEvent::Administered(AdminAction::TemporaryPassword),
                AccountEvent::Administered(AdminAction::WaivePasswordChange),
            ]
        );
        world.db.close().await.expect("close");
        database.cleanup().await;
    })
}

/// A due review (a password reset) meets one batch of a temporary password and a waiver (47,
/// #720, intended): the review ends, as a temporary password ends it (#689), no change is due,
/// and the temporary password signs in unrestricted. Both ends are audited with the actor. A
/// product that doesn't want it refuses the waiver in `may_administer_in` when the target's
/// `access_review_due()`.
pub(super) fn a_waiver_with_a_temporary_password_ends_a_due_review(
    backend: Backend,
) -> Pin<Box<impl Future<Output = ()>>> {
    Box::pin(async move {
        use super::access_review::{password_factor, reset, restriction_of, sign_in_by};
        use super::admin_batch::run;

        let (database, db) = backend.open().await;
        let world = world(db).await;
        seed(&world.db, 54, "proven", "active").await;
        let sessions = sessions(&world).await;
        let (flows, _worker) = world.flows();
        let factor = Box::pin(reset(&world, &flows, 54)).await;
        let review = Box::pin(sign_in_by(&world, &sessions, factor))
            .await
            .into_tokens();
        let hash = temporary_password(&world).await;
        let batch = [
            AdminChange::PasswordChange(PasswordChangeDue::Waived),
            AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep),
        ];
        assert_eq!(
            Box::pin(run(&world, &flows, 54, &batch))
                .await
                .expect("batch")
                .0,
            AdminOutcome::Done
        );
        let account = find_account(&world, 54).await;
        assert!(!account.must_change_password(), "no change due");
        assert!(!account.access_review_due(), "the review ended");
        assert_eq!(
            restriction_of(&sessions, &review.access_token).await,
            None,
            "the reset's session ended"
        );
        let password = Box::pin(password_factor(&world, 54, "temporary one"))
            .await
            .expect("admitted");
        let signed_in = Box::pin(sign_in_by(&world, &sessions, password))
            .await
            .into_tokens();
        assert_eq!(
            restriction_of(&sessions, &signed_in.access_token).await,
            Some(Restriction::None),
            "the temporary password signs in unrestricted"
        );
        let audited: Vec<AccountEvent> = world
            .audits()
            .await
            .into_iter()
            .filter(|(_, _, context)| context == "admin")
            .map(|(event, _, _)| event)
            .collect();
        for event in [
            AccountEvent::Administered(AdminAction::TemporaryPassword),
            AccountEvent::Administered(AdminAction::WaivePasswordChange),
            AccountEvent::AccessReviewFinished,
        ] {
            assert!(audited.contains(&event), "{event:?} in {audited:?}");
        }
        world.db.close().await.expect("close");
        database.cleanup().await;
    })
}

/// A temporary password (R8): set, a change due, signed out everywhere, the outstanding reset
/// link ended (it was issued before; a new request issues a new one), the notice mailed, audited.
/// With "remove other ways in", the product's credentials go too. The standing stays (a
/// temporary password vouches for no address); a disabled account is refused with only the
/// refusal audited.
pub(super) async fn a_temporary_password_ends_the_reset_links(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    for (id, standing, status) in [
        (1, "proven", "active"),
        (2, "unchecked", "active"),
        (3, "assumed", "disabled"),
    ] {
        seed(&world.db, id, standing, status).await;
    }
    deliver(&world, &[(MailFlow::PasswordReset, "user1@example.com")]).await;
    let link = super::activation::last_link(&world, "user1@example.com").await;
    let hash = temporary_password(&world).await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        administer(
            &world,
            &flows,
            1,
            AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep)
        )
        .await,
        (AdminOutcome::Done, true)
    );
    let account = find_account(&world, 1).await;
    assert!(account.has_password() && account.must_change_password());
    assert_eq!(account.session_version().value(), 2);
    assert!(
        matches!(account.standing(), EmailStanding::Proven { .. }),
        "still proven"
    );
    assert!(
        matches!(
            confirm_reset(&flows, &link, "a password of my own").await,
            aster_forge_auth::flows::PasswordReset::LinkNotValid
        ),
        "the link issued before is dead"
    );
    assert_eq!(notices(&world, "password_changed").await, 1);
    assert!(
        world
            .hooks
            .0
            .credentials_removed
            .lock()
            .expect("removed")
            .is_empty(),
        "kept"
    );
    assert_eq!(
        administer(
            &world,
            &flows,
            2,
            AdminChange::TemporaryPassword(&hash, OtherWaysIn::Remove)
        )
        .await,
        (AdminOutcome::Done, true)
    );
    assert_eq!(
        find_account(&world, 2).await.standing(),
        EmailStanding::Unchecked,
        "the standing stays: a temporary password vouches for no address"
    );
    assert_eq!(
        *world.hooks.0.credentials_removed.lock().expect("removed"),
        [AccountId::new(2)],
        "the other ways in removed"
    );
    assert_eq!(
        administer(
            &world,
            &flows,
            3,
            AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep)
        )
        .await,
        (AdminOutcome::Refused, false)
    );
    let disabled = find_account(&world, 3).await;
    assert!(!disabled.has_password(), "nothing written");
    assert_eq!(disabled.session_version().value(), 1);
    assert_eq!(
        admin_events(&world.audits().await),
        [
            AccountEvent::Administered(AdminAction::TemporaryPassword),
            AccountEvent::Administered(AdminAction::TemporaryPassword),
            AccountEvent::AdministrationRefused(AdminAction::TemporaryPassword),
        ]
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A temporary password vouches for no address: the standing stays. An account awaiting
/// activation still can't sign in; activate it in the same batch.
pub(super) async fn a_temporary_password_keeps_the_standing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let hash = temporary_password(&world).await;
    let (flows, _worker) = world.flows();
    for (id, seeded, standing) in [
        (4, "awaiting_activation", EmailStanding::AwaitingActivation),
        (5, "assumed", EmailStanding::Assumed),
    ] {
        seed(&world.db, id, seeded, "active").await;
        assert_eq!(
            administer(
                &world,
                &flows,
                id,
                AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep)
            )
            .await,
            (AdminOutcome::Done, true)
        );
        assert_eq!(
            find_account(&world, id).await.standing(),
            standing,
            "{seeded}"
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Disabling ends sessions and the reset link issued before; enabling again doesn't bring the
/// link back. Each status change once: the same status again is nothing to do. "Sign out
/// everywhere" moves the version alone.
pub(super) async fn disabling_ends_the_reset_links(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 4, "assumed", "active").await;
    deliver(&world, &[(MailFlow::PasswordReset, "user4@example.com")]).await;
    let link = super::activation::last_link(&world, "user4@example.com").await;
    let (flows, _worker) = world.flows();
    let disable = AdminChange::Status(AccountStatus::Disabled);
    let enable = AdminChange::Status(AccountStatus::Active);
    assert_eq!(
        administer(&world, &flows, 4, disable).await.0,
        AdminOutcome::Done
    );
    assert_eq!(
        administer(&world, &flows, 4, disable).await.0,
        AdminOutcome::NothingToDo
    );
    assert_eq!(
        administer(&world, &flows, 4, enable).await.0,
        AdminOutcome::Done
    );
    let account = find_account(&world, 4).await;
    assert_eq!(account.status(), AccountStatus::Active);
    assert_eq!(account.session_version().value(), 3, "both changes");
    assert!(
        matches!(
            confirm_reset(&flows, &link, "a password of my own").await,
            aster_forge_auth::flows::PasswordReset::LinkNotValid
        ),
        "the link issued before the disabling stays dead once enabled"
    );
    assert_eq!(
        administer(&world, &flows, 4, AdminChange::EndSessions)
            .await
            .0,
        AdminOutcome::Done
    );
    assert_eq!(find_account(&world, 4).await.session_version().value(), 4);
    assert_eq!(
        admin_events(&world.audits().await),
        [
            AccountEvent::Administered(AdminAction::Disable),
            AccountEvent::Administered(AdminAction::Enable),
            AccountEvent::Administered(AdminAction::EndSessions),
        ]
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Activating an account awaiting activation makes it assumed and ends its window, so the
/// removal leaves it alone; any other account: nothing to do.
pub(super) async fn activation_by_an_administrator_ends_the_window(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    super::registration::registered(&world, "alice").await;
    seed(&world.db, 5, "proven", "active").await;
    let alice = super::registration::find(&world, "alice")
        .await
        .expect("alice")
        .id()
        .get();
    let (flows, _worker) = world.flows();
    assert_eq!(
        administer(&world, &flows, alice, AdminChange::Activate)
            .await
            .0,
        AdminOutcome::Done
    );
    let account = find_account(&world, alice).await;
    assert_eq!(account.standing(), EmailStanding::Assumed);
    assert_eq!(account.registration_expires_at(), None);
    assert_eq!(
        administer(&world, &flows, 5, AdminChange::Activate).await.0,
        AdminOutcome::NothingToDo
    );
    world.clock.set(at(T0 + 3600));
    let removed = flows
        .delete_unactivated(NonZeroU32::new(100).expect("limit"))
        .await
        .expect("upkeep");
    assert_eq!(removed.accounts, 0, "{removed:?}");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Removing the second factors deletes the TOTP secret and the recovery codes, ends the sessions
/// and mails the notice; with none, nothing to do (no version bump, no mail). Without feature
/// `mfa` the product has none (`NoSecondFactors`): only the second half runs, through the
/// executor's and the batch's arms for it.
pub(super) async fn removing_second_factors_ends_sessions(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 6, "proven", "active").await;
    let (flows, _worker) = world.flows();
    #[cfg(feature = "mfa")]
    {
        let store = mfa(&world);
        let accounts = world.accounts.clone();
        with_transaction(&AuthConnection::new(&world.db), async |auth| {
            let held = hold(&accounts, auth, AccountId::new(6)).await;
            store
                .replace_recovery_codes_in(held, RecoveryCodeCount::new::<2>())
                .await
                .map(|_| ())
        })
        .await
        .expect("recovery codes");
        assert_eq!(
            administer(&world, &flows, 6, AdminChange::RemoveSecondFactor).await,
            (AdminOutcome::Done, true)
        );
        assert_eq!(
            store
                .status(AccountId::new(6))
                .await
                .expect("status")
                .recovery_codes_remaining,
            0
        );
        assert_eq!(find_account(&world, 6).await.session_version().value(), 2);
        assert_eq!(notices(&world, "second_factor_removed").await, 1);
    }
    let version = find_account(&world, 6).await.session_version().value();
    let mailed = notices(&world, "second_factor_removed").await;
    assert_eq!(
        administer(&world, &flows, 6, AdminChange::RemoveSecondFactor).await,
        (AdminOutcome::NothingToDo, false)
    );
    assert_eq!(
        find_account(&world, 6).await.session_version().value(),
        version
    );
    assert_eq!(notices(&world, "second_factor_removed").await, mailed);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A rename claims the name as a registration does: another account's name (live or deleted) or
/// a registration's hold is taken; the old name is free afterwards; the same name is nothing to
/// do; an account awaiting activation is not renamed.
pub(super) async fn a_rename_claims_the_name(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 7, "proven", "active").await;
    seed(&world.db, 8, "proven", "active").await;
    // A deleted account keeps its name: nobody takes it.
    seed(&world.db, 11, "proven", "active").await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET deleted_at = updated_at, email = NULL, \
             email_standing = NULL, email_proven_at = NULL, status = 'disabled' WHERE id = 11"
        ))
        .await
        .expect("deleted");
    super::registration::registered(&world, "alice").await;
    assert_eq!(
        super::registration::answer(&world, "bobby", "user8@example.com").await,
        super::registration::Answer::CheckYourMail,
        "bobby is held: the address is taken"
    );
    let name = |text: &str| UsernamePolicy::ASCII_4_TO_16.parse(text).expect("name");
    let (flows, _worker) = world.flows();
    for (taken, why) in [
        ("user8", "another account"),
        ("user11", "a deleted account"),
        ("bobby", "a hold"),
        ("alice", "a registration"),
    ] {
        assert_eq!(
            administer(&world, &flows, 7, AdminChange::Rename(&name(taken)))
                .await
                .0,
            AdminOutcome::UsernameTaken,
            "{why}"
        );
    }
    assert_eq!(
        administer(&world, &flows, 7, AdminChange::Rename(&name("user7")))
            .await
            .0,
        AdminOutcome::NothingToDo
    );
    assert_eq!(
        administer(&world, &flows, 7, AdminChange::Rename(&name("carol")))
            .await
            .0,
        AdminOutcome::Done
    );
    assert_eq!(find_account(&world, 7).await.username(), "carol");
    assert_eq!(
        administer(&world, &flows, 8, AdminChange::Rename(&name("user7")))
            .await
            .0,
        AdminOutcome::Done,
        "the old name is free"
    );
    let alice = super::registration::find(&world, "alice")
        .await
        .expect("alice")
        .id()
        .get();
    assert_eq!(
        administer(&world, &flows, alice, AdminChange::Rename(&name("dave")))
            .await
            .0,
        AdminOutcome::AwaitsActivation
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The product decides every change under the lock, and is told who acts: a session's account
/// (its own, when it acts on itself), or `AdminActor::Offline` from the command line. A refusal
/// writes only its audit, naming the actor.
pub(super) async fn the_product_decides_and_the_actor_is_audited(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 9, "proven", "active").await;
    seed(&world.db, 10, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (token, _) = sign_in(&world, &sessions, 9).await;
    let live = sessions.live(&token).await.expect("live").expect("live");
    let proof = SessionProof::new(&live).expect("a full session");
    let (flows, _worker) = world.flows();
    world.hooks.0.refuse_admin.store(true, Ordering::SeqCst);
    assert_eq!(
        administer_as(
            &world,
            &flows,
            &Actor::Session(&proof),
            10,
            AdminChange::EndSessions
        )
        .await,
        (AdminOutcome::Refused, false)
    );
    assert_eq!(find_account(&world, 10).await.session_version().value(), 1);
    world.hooks.0.refuse_admin.store(false, Ordering::SeqCst);
    assert_eq!(
        administer_as(
            &world,
            &flows,
            &Actor::Session(&proof),
            10,
            AdminChange::EndSessions
        )
        .await
        .0,
        AdminOutcome::Done
    );
    assert_eq!(
        administer(&world, &flows, 10, AdminChange::EndSessions)
            .await
            .0,
        AdminOutcome::Done
    );
    // On its own account: told its own id (one account, locked once). Last: it ends the proof.
    let own = AdminChange::EndSessions;
    let by = Actor::Session(&proof);
    assert_eq!(
        administer_as(&world, &flows, &by, 9, own).await.0,
        AdminOutcome::Done
    );
    assert_eq!(
        *world.hooks.0.admin_asked.lock().expect("asked"),
        [
            (
                AdminActor::Account(AccountId::new(9)),
                AdminAction::EndSessions
            ),
            (
                AdminActor::Account(AccountId::new(9)),
                AdminAction::EndSessions
            ),
            (AdminActor::Offline, AdminAction::EndSessions),
            (
                AdminActor::Account(AccountId::new(9)),
                AdminAction::EndSessions
            ),
        ]
    );
    let audits = world.audits().await;
    let admin: Vec<_> = audits
        .iter()
        .filter(|(event, _, _)| {
            matches!(
                event,
                AccountEvent::Administered(_) | AccountEvent::AdministrationRefused(_)
            )
        })
        .map(|(event, actor, _)| (*event, actor.get()))
        .collect();
    assert_eq!(
        admin,
        [
            (
                AccountEvent::AdministrationRefused(AdminAction::EndSessions),
                9
            ),
            (AccountEvent::Administered(AdminAction::EndSessions), 9),
            (AccountEvent::Administered(AdminAction::EndSessions), 10),
            (AccountEvent::Administered(AdminAction::EndSessions), 9),
        ],
        "the actor, or the account itself from the command line"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A temporary password the verifier hashed, as a product passes one.
pub(super) async fn temporary_password(world: &World) -> NewPasswordHash {
    world
        .credentials
        .hash_new_password("temporary one")
        .await
        .expect("hash")
}

/// The password policy refuses a new password before any hash: too short, too long, a control
/// character, anything outside ASCII. An accepted password is hashed as typed and signs in with
/// exactly what was typed.
pub(super) async fn new_passwords_meet_the_policy_and_are_hashed_as_typed(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let refused = world.credentials.password_policy().check("").unwrap_err();
    for password in [
        "密码好",
        "密码好密码好密码好",
        "seven c",
        &"x".repeat(129),
        "password\u{7}",
    ] {
        assert!(
            matches!(
                world.credentials.hash_new_password(password).await,
                Err(NewPasswordError::Rejected(rejected)) if rejected == refused
            ),
            "{password:?}"
        );
    }

    // Spaces are characters like any other.
    let typed = " correct horse ";
    let hash = world
        .credentials
        .hash_new_password(typed)
        .await
        .expect("within the policy");
    let (flows, _worker) = world.flows();
    seed(&world.db, 6, "assumed", "active").await;
    assert_eq!(
        administer(
            &world,
            &flows,
            6,
            AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep)
        )
        .await,
        (AdminOutcome::Done, true)
    );
    assert!(super::reset::signs_in(&world, "user6", typed).await);
    assert!(!super::reset::signs_in(&world, "user6", typed.trim()).await);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The policy guards new passwords only; a sign-in applies none. Stored passwords the policy
/// would now refuse (set before it, or imported) still sign in with exactly what was typed:
/// longer than its maximum, or with characters outside ASCII.
pub(super) async fn stored_passwords_outside_the_policy_still_sign_in(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    for (id, stored) in [(7, "x".repeat(200)), (8, "密码好".to_owned())] {
        assert!(matches!(
            world.credentials.hash_new_password(&stored).await,
            Err(NewPasswordError::Rejected(_))
        ));
        let hash = aster_forge_auth::accounts::test_support::new_password_hash(
            hasher().hash_password(&stored).await.expect("hash"),
        );
        seed(&world.db, id, "assumed", "active").await;
        assert_eq!(
            administer(
                &world,
                &flows,
                id,
                AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep)
            )
            .await,
            (AdminOutcome::Done, true)
        );
        assert!(super::reset::signs_in(&world, &format!("user{id}"), &stored).await);
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A product rule asking for a digit.
fn needs_digit(password: &str) -> Result<(), PasswordRuleViolation> {
    if password.bytes().any(|byte| byte.is_ascii_digit()) {
        Ok(())
    } else {
        Err(PasswordRuleViolation::new("needs_digit"))
    }
}

/// The request validator's check (`password_policy()`) and the hash (`hash_new_password`) give
/// the same answer, with and without the product's rule.
pub(super) async fn the_validator_and_the_hash_agree(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let with_rule = world.credentials.clone().with_password_rule(needs_digit);
    for verifier in [&world.credentials, &with_rule] {
        for password in ["password", "password1", "short", "密码好密码好密码好"] {
            let checked = verifier.password_policy().check(password);
            let hashed = verifier.hash_new_password(password).await;
            match (checked, hashed) {
                (Ok(()), Ok(_)) => {}
                (Err(rejected), Err(NewPasswordError::Rejected(hashed))) => {
                    assert_eq!(rejected, hashed, "{password:?}");
                }
                (checked, hashed) => panic!("{password:?}: {checked:?} vs {hashed:?}"),
            }
        }
    }
    assert_eq!(
        with_rule.password_policy().check("password"),
        Err(PasswordRejected::Rule(PasswordRuleViolation::new(
            "needs_digit"
        )))
    );
    assert!(
        world
            .credentials
            .password_policy()
            .check("password")
            .is_ok()
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
