//! What a password change ends besides the other browser sessions (review-649): a launcher's
//! bearer session, a sign-in waiting for its second factor, and the old pair's refresh token; and
//! what a stale session's attempt does not spend.

use aster_forge_auth::accounts::AccountStoreError;
use aster_forge_auth::flows::PasswordChange;
use aster_forge_auth::mfa::{ImportedTotp, MfaSecretKeys, TotpImport, TotpImportSecret};
use aster_forge_auth::sessions::{
    BearerIssue, BearerSessions, PendingToken, Refresh, RefreshRefusal, Sessions,
};
use aster_forge_auth::sign_in::EmailCodes;
use aster_forge_auth::sign_in::{
    ContinuedLock, FirstFactor, PasskeyVerification, SecondFactorInput, SignInDecision, SignInLock,
};
use aster_forge_auth::stage::Mfa;
use aster_forge_auth::tokens::{AuthTokenPair, TokenLifetime};
use sea_orm_migration::SchemaManager;

use super::admin::{LIFETIMES, budget, find_account, mfa, sessions};
use super::password::{CURRENT, NEW, change, change_by, proof, with_password};
use super::reset::signs_in;
use super::*;

/// Gives `id` an active TOTP factor, as a product's import writes one.
async fn with_totp(world: &World, id: i64) {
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
async fn pair(world: &World, sessions: &Sessions, id: i64) -> AuthTokenPair {
    let factor = FirstFactor::passkey(
        &find_account(world, id).await,
        PasskeyVerification::UserVerified,
    );
    let (store, budget, accounts) = (mfa(world), budget(world).await, world.accounts.clone());
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("may sign in");
        };
        let SignInDecision::Completed(signed_in) = store
            .second_factor_in(
                pending.advance::<Mfa>(),
                SecondFactorInput::None,
                &budget,
                &EmailCodes::not_offered_for_tests(),
            )
            .await
            .expect("second factor")
        else {
            panic!("both factors");
        };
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
    let (store, budget, accounts) = (mfa(world), budget(world).await, world.accounts.clone());
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("may sign in");
        };
        let SignInDecision::Completed(signed_in) = store
            .second_factor_in(
                pending.advance::<Mfa>(),
                SecondFactorInput::None,
                &budget,
                &EmailCodes::not_offered_for_tests(),
            )
            .await
            .expect("second factor")
        else {
            panic!("both factors");
        };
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
        match store
            .second_factor_in(
                pending.advance::<Mfa>(),
                SecondFactorInput::None,
                &budget,
                &EmailCodes::not_offered_for_tests(),
            )
            .await
            .expect("second factor")
        {
            SignInDecision::SecondFactorNeeded(token) => Ok::<_, AccountStoreError>(token),
            other => panic!("the code is asked for, got {}", other.as_str()),
        }
    })
    .await
    .expect("pending")
}

/// Whether the waiting sign-in `token` may still continue.
async fn continues(world: &World, sessions: &Sessions, token: &PendingToken) -> bool {
    let Some(found) = sessions.find_pending(token.token()).await.expect("lookup") else {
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
    with_totp(&world, 35).await;
    let sessions = sessions(&world).await;
    let this = pair(&world, &sessions, 35).await;
    let launcher = bearer(&world, &sessions, 35).await;
    let code_asked = waiting(&world, 35).await;
    assert!(sessions.bearer(&launcher).await.expect("bearer").is_some());
    assert!(continues(&world, &sessions, &code_asked).await, "before");
    let (flows, _worker) = world.flows();
    let PasswordChange::Changed(issued) =
        change(&flows, &sessions, &this.access_token, CURRENT, NEW).await
    else {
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

/// A stale session is told to sign in again before its password is checked: its wrong passwords
/// spend none of the owner's sign-in backoff (three would start one).
pub(super) async fn a_stale_session_spends_no_backoff(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 36, "proven", "active").await;
    with_password(&world, 36).await;
    let sessions = sessions(&world).await;
    let this = pair(&world, &sessions, 36).await;
    let asked = proof(&sessions, &this.access_token).await;
    let (flows, _worker) = world.flows();
    world.clock.set(at(T0 + 11 * 60));
    for _ in 0..4 {
        assert_eq!(
            change_by(&flows, &sessions, &asked, "not the password", NEW)
                .await
                .as_str(),
            "sign_in_again"
        );
    }
    assert!(
        signs_in(&world, "user36", CURRENT).await,
        "no backoff: the stale attempts were never counted"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
