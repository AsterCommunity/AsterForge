//! What a password change ends besides the other browser sessions (review-649): a launcher's
//! bearer session, a sign-in waiting for its second factor, and the old pair's refresh token; and
//! a session older than a recent sign-in, which proves itself with the current password.

use aster_forge_auth::accounts::AccountStoreError;
use aster_forge_auth::flows::PasswordChange;
use aster_forge_auth::sessions::{
    BearerIssue, BearerSessions, Recency, Refresh, RefreshRefusal, SessionLock, SessionProof,
    Sessions,
};
use aster_forge_auth::sign_in::{FirstFactor, PasskeyVerification, SignInLock};
#[cfg(feature = "mfa")]
use aster_forge_auth::{
    mfa::{ImportedTotp, MfaSecretKeys, TotpImport, TotpImportSecret},
    sessions::PendingToken,
    sign_in::{ContinuedLock, SecondFactorInput, SignInDecision},
};

use aster_forge_auth::tokens::{AuthTokenPair, TokenLifetime};
#[cfg(feature = "mfa")]
use sea_orm_migration::SchemaManager;

use super::admin::{LIFETIMES, complete, find_account, sessions};
#[cfg(feature = "mfa")]
use super::admin::{budget, mfa, step};
#[cfg(not(feature = "mfa"))]
use super::password::change;
use super::password::{CURRENT, NEW, change_by, proof, with_password};
use super::reset::signs_in;
use super::*;
#[cfg(feature = "mfa")]
use super::{access_review::totp_code, password::change_with};
#[cfg(feature = "mfa")]
use aster_forge_auth::sign_in::ReverifyInput;

#[cfg(feature = "mfa")]
/// Gives `id` an active TOTP factor, as a product's import writes one.
pub(super) async fn with_totp(world: &World, id: i64) {
    let import = TotpImport::new(
        MfaSecretKeys::new(master()),
        aster_forge_db::clock::Clock::new(world.clock.clone()),
    );
    import
        .run(
            &SchemaManager::new(&world.db),
            vec![ImportedTotp::new(
                AccountId::new(id),
                TotpImportSecret::new(b"12345678901234567890".to_vec()),
                at(T0 - 60),
                None,
            )],
        )
        .await
        .expect("import");
}

/// A browser session of `id` signed in with a passkey (both factors): its pair.
pub(super) async fn pair(world: &World, sessions: &Sessions, id: i64) -> AuthTokenPair {
    let factor = FirstFactor::passkey(
        &find_account(world, id).await,
        PasskeyVerification::UserVerified,
    );
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("may sign in");
        };
        let signed_in = complete(world, pending).await;
        Ok::<_, AccountStoreError>(sessions.issue_in(signed_in, LIFETIMES).await?.1)
    })
    .await
    .expect("issue")
    .into_tokens()
}

/// A launcher's bearer session of `id`: its token.
async fn bearer(world: &World, sessions: &Sessions, id: i64) -> String {
    let factor = FirstFactor::passkey(
        &find_account(world, id).await,
        PasskeyVerification::UserVerified,
    );
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("may sign in");
        };
        let signed_in = complete(world, pending).await;
        let lifetime = TokenLifetime::secs::<86_400>();
        Ok::<_, AccountStoreError>(
            match sessions
                .issue_bearer_in(signed_in, lifetime, BearerSessions::new::<10>())
                .await?
            {
                BearerIssue::Issued(_, issued) => issued.into_token().into_string(),
                BearerIssue::Restricted(..) => panic!("unrestricted"),
            },
        )
    })
    .await
    .expect("bearer")
}

#[cfg(feature = "mfa")]
/// A sign-in of `id` by a passkey without user verification, waiting for its TOTP code.
async fn waiting(world: &World, id: i64) -> PendingToken {
    let factor = FirstFactor::passkey(
        &find_account(world, id).await,
        PasskeyVerification::PresenceOnly,
    );
    let (store, budget, accounts) = (mfa(world), budget(world).await, world.accounts.clone());
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("may sign in");
        };
        let decision = step(world, &store, pending, SecondFactorInput::None, &budget)
            .await
            .expect("second factor");
        if let SignInDecision::SecondFactorNeeded(token) = decision {
            Ok::<_, AccountStoreError>(token)
        } else {
            panic!("the code is asked for, got {}", decision.as_str())
        }
    })
    .await
    .expect("pending")
}

#[cfg(feature = "mfa")]
/// Whether the waiting sign-in `token` may still continue.
async fn continues(world: &World, sessions: &Sessions, token: &PendingToken) -> bool {
    let Some(found) = sessions
        .find_pending(CookieHeaders::new(
            &[pending_header(token).as_str()],
            https(),
        ))
        .await
        .expect("lookup")
    else {
        return false;
    };
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok::<_, AccountStoreError>(matches!(
            accounts.continue_sign_in(auth, &found).await?,
            ContinuedLock::Pending(_)
        ))
    })
    .await
    .expect("continue")
}

/// A change ends the account's bearer session and the sign-in waiting for its code; the old
/// pair's refresh token is answered "ended" (not "reused", which would revoke the session) and the
/// carried-over pair stays live.
pub(super) async fn a_change_ends_every_other_way_in(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 35, "proven", "active").await;
    with_password(&world, 35).await;
    // With second factors, a sign-in waiting for its code is one more way in.
    #[cfg(feature = "mfa")]
    with_totp(&world, 35).await;
    let sessions = sessions(&world).await;
    let this = pair(&world, &sessions, 35).await;
    let launcher = bearer(&world, &sessions, 35).await;
    #[cfg(feature = "mfa")]
    let code_asked = waiting(&world, 35).await;
    assert!(sessions.bearer(&launcher).await.expect("bearer").is_some());
    #[cfg(feature = "mfa")]
    assert!(continues(&world, &sessions, &code_asked).await, "before");
    let (flows, _worker) = world.flows();
    // A TOTP account changes it with its code too (#861).
    #[cfg(feature = "mfa")]
    let changed = change_with(
        &flows,
        &sessions,
        &proof(&sessions, &this.access_token).await,
        ReverifyInput::Totp(&totp_code(b"12345678901234567890", T0)),
        &budget(&world).await,
    )
    .await;
    #[cfg(not(feature = "mfa"))]
    let changed = change(&flows, &sessions, &this.access_token, CURRENT, NEW).await;
    let PasswordChange::Changed(issued) = changed else {
        panic!("changed");
    };
    let carried = issued.into_tokens();
    assert!(
        sessions.bearer(&launcher).await.expect("bearer").is_none(),
        "the launcher's session ended"
    );
    let unrevoked = world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT COUNT(*) FROM aster_forge_auth_sessions \
             WHERE account_id = 35 AND revoked_at IS NULL",
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("count");
    assert_eq!(
        unrevoked, 1,
        "every other row of both kinds is revoked, not only outdated"
    );
    #[cfg(feature = "mfa")]
    assert!(
        !continues(&world, &sessions, &code_asked).await,
        "the sign-in waiting for its code must start again"
    );
    assert!(matches!(
        sessions
            .refresh(&this.refresh_token, LIFETIMES)
            .await
            .expect("refresh"),
        Refresh::Refused(RefreshRefusal::Ended)
    ));
    assert!(
        sessions
            .live(&carried.access_token)
            .await
            .expect("live")
            .is_some(),
        "the old refresh token did not revoke the carried-over session"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A session signed in longer than `RECENT_SIGN_IN` ago changes the password with the current
/// one, without a confirmation first (#861). Its wrong passwords are counted by the sign-in
/// backoff like a sign-in's: three start a wait, which refuses even the right one until it
/// passes, and nothing is written until then.
pub(super) async fn a_stale_session_proves_itself_with_the_current_password(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 36, "proven", "active").await;
    with_password(&world, 36).await;
    let sessions = sessions(&world).await;
    let this = pair(&world, &sessions, 36).await;
    let asked = proof(&sessions, &this.access_token).await;
    let (flows, _worker) = world.flows();
    world.clock.set(at(T0 + 11 * 60));
    for _ in 0..3 {
        assert_eq!(
            change_by(&flows, &sessions, &asked, "not the password", NEW)
                .await
                .as_str(),
            "wrong_password"
        );
    }
    assert!(
        matches!(
            change_by(&flows, &sessions, &asked, CURRENT, NEW).await,
            PasswordChange::Backoff { .. }
        ),
        "three wrong passwords start the sign-in backoff"
    );
    assert_eq!(
        find_account(&world, 36).await.session_version().value(),
        1,
        "nothing written"
    );
    assert!(
        !signs_in(&world, "user36", CURRENT).await,
        "the same backoff as a sign-in's"
    );
    world.clock.set(at(T0 + 12 * 60));
    let PasswordChange::Changed(issued) = change_by(&flows, &sessions, &asked, CURRENT, NEW).await
    else {
        panic!("a session twelve minutes old changes it with the current password");
    };
    assert!(signs_in(&world, "user36", NEW).await, "the new password");
    // The change records no sign-in: every other recent action still asks for a confirmation.
    let carried = sessions
        .live(&issued.into_tokens().access_token)
        .await
        .expect("live")
        .expect("goes on");
    assert_eq!(carried.recent_until(), None, "still signed in at T0");
    let session = SessionProof::new(&carried).expect("a full session");
    let accounts = world.accounts.clone();
    let held = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok::<_, AccountStoreError>(matches!(
            accounts
                .lock_session(auth, &session, Recency::Recent)
                .await?,
            SessionLock::Held(_)
        ))
    })
    .await
    .expect("lock");
    assert!(!held, "a recent action refuses the stale session");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
