//! Pending sign-ins: the first request of a TOTP account starts one and answers with its token; the
//! second continues it from the token alone, while the account's version, the row's expiry and the
//! per-account cap allow, and completing it deletes the row.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::num::NonZeroU32;

use aster_forge_auth::PENDING_SIGN_INS_TABLE;
use aster_forge_auth::accounts::{Account, AccountStore};
use aster_forge_auth::sessions::{
    PENDING_SIGN_IN_LIFETIME, PENDING_SIGN_INS_KEPT, PendingLookup, PendingToken, SessionTokens,
    Sessions,
};
use aster_forge_auth::sign_in::SignInDecision;
use aster_forge_auth::sign_in::{ContinuedLock, SignInLock};
use aster_forge_auth::sign_in::{FirstFactor, PasskeyVerification, SecondFactorInput};
use aster_forge_auth::tokens::{JwtDomain, JwtKey, JwtLeeway, JwtVerifier};

use super::sign_in::StepError;
use super::*;

/// The account store reading `clock`: it dates the pending rows and judges their expiry.
async fn accounts_at(db: &DatabaseConnection, clock: Arc<TestClock>) -> AccountStore {
    let ready = migrate_mfa(db, clock).await.expect("migrate");
    AccountStore::connect(&ready, ()).expect("account store")
}

/// The first request of a sign-in by `first` without a code, on an account with TOTP: the pending
/// sign-in it starts.
pub(super) async fn started(
    db: &DatabaseConnection,
    store: &Stores,
    accounts: &AccountStore,
    first: &FirstFactor,
) -> PendingToken {
    let budget = ample().await;
    with_transaction(&AuthConnection::new(db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, first).await? else {
            panic!("the account may sign in");
        };
        match store
            .step(
                pending.advance::<aster_forge_auth::stage::Flow>(),
                SecondFactorInput::None,
                &budget,
            )
            .await?
        {
            SignInDecision::SecondFactorNeeded(token) => Ok::<_, StepError>(token),
            other => panic!("the code is asked for, got {}", other.as_str()),
        }
    })
    .await
    .expect("the first request")
}

/// The second request of `token` with `input`: the decision's name, or `sign_in_again` when the
/// continuation is refused. A completed sign-in is `account`'s.
pub(super) async fn continued(
    db: &DatabaseConnection,
    store: &Stores,
    accounts: &AccountStore,
    token: &PendingToken,
    account: AccountId,
    input: SecondFactorInput<'_>,
) -> &'static str {
    continued_by(
        db,
        store,
        accounts,
        (token.id(), &token_of(token)),
        account,
        input,
    )
    .await
}

/// [`continued`] by the pending sign-in's id and token: found on the connection, then continued
/// in a transaction of its own.
async fn continued_by(
    db: &DatabaseConnection,
    store: &Stores,
    accounts: &AccountStore,
    (id, token): (&str, &str),
    account: AccountId,
    input: SecondFactorInput<'_>,
) -> &'static str {
    // An unknown token (completed, dropped, cleaned) gets the same answer as a refused one.
    let Some(found) = store
        .sessions
        .find_pending(CookieHeaders::new(
            &[format!("__Host-aster-forge-pending-sign-in-{id}={token}").as_str()],
            https(),
        ))
        .await
        .expect("lookup")
    else {
        return "sign_in_again";
    };
    continued_from(db, store, accounts, &found, (id, account), input).await
}

/// The continuation of `found`, in a transaction of its own: the decision's name, or
/// `sign_in_again`. A continued sign-in is `id`, of `account`.
async fn continued_from(
    db: &DatabaseConnection,
    store: &Stores,
    accounts: &AccountStore,
    found: &PendingLookup,
    (id, account): (&str, AccountId),
    input: SecondFactorInput<'_>,
) -> &'static str {
    let budget = ample().await;
    with_transaction(&AuthConnection::new(db), async |auth| {
        let pending = match accounts.continue_sign_in(auth, found).await? {
            ContinuedLock::Pending(pending) => pending,
            ContinuedLock::SignInAgain(clear) => {
                assert_clears(&clear, id);
                return Ok::<_, StepError>("sign_in_again");
            }
        };
        assert_eq!(pending.pending_id(), id, "the token's own sign-in");
        assert_eq!(pending.account().id(), account, "the token's own account");
        let decision = store.step(pending, input, &budget).await?;
        match &decision {
            SignInDecision::Completed(signed_in) => {
                let [clear] = signed_in.cookies.as_slice() else {
                    panic!("one cookie cleared: {:?}", signed_in.cookies);
                };
                assert_clears(clear, id);
            }
            SignInDecision::SignInAgain(clear) => assert_clears(clear, id),
            // The sign-in goes on: its cookie stays.
            SignInDecision::SecondFactorNeeded(())
            | SignInDecision::Rejected
            | SignInDecision::Limited { .. } => {}
        }
        Ok(decision.as_str())
    })
    .await
    .expect("the second request")
}

/// Asserts `clear` removes the cookie of the pending sign-in `id`, as rendered.
pub(super) fn assert_clears(clear: &aster_forge_auth::cookies::CookieIntent, id: &str) {
    assert_eq!(
        https().render(clear).as_str(),
        format!(
            "__Host-aster-forge-pending-sign-in-{id}=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax; \
             Secure"
        )
    );
}

/// `id` as read now.
async fn account_of(store: &Stores, db: &DatabaseConnection, id: AccountId) -> Account {
    store
        .accounts
        .find_in(db, id)
        .await
        .expect("read")
        .expect("seeded")
}

/// Whether `token` finds no pending sign-in any more.
async fn gone(store: &Stores, token: &PendingToken) -> bool {
    store
        .sessions
        .find_pending(CookieHeaders::new(
            &[pending_header(token).as_str()],
            https(),
        ))
        .await
        .expect("lookup")
        .is_none()
}

/// The pending rows of `account`.
async fn pending_rows(db: &DatabaseConnection, account: AccountId) -> i64 {
    scalar::<i64>(
        db,
        &format!("SELECT COUNT(*) FROM {PENDING_SIGN_INS_TABLE} WHERE account_id = {account}"),
    )
    .await
    .unwrap_or_default()
}

fn lifetime() -> i64 {
    <i64 as TryFrom<u64>>::try_from(PENDING_SIGN_IN_LIFETIME.as_secs()).expect("seconds")
}

/// A pending sign-in continues with a code, once: a wrong code leaves it for another try, the
/// right one completes it and deletes the row, and the token then continues nothing.
pub(super) async fn a_pending_sign_in_completes_once(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, TestClock::at(T0)).await;
    adopt_fixed(&db, &store, ALICE).await;
    let alice = account_of(&store, &db, ALICE).await;
    let first = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    let token = started(&db, &store, &store.accounts, &first).await;
    assert_eq!(
        pending_rows(&db, ALICE).await,
        1,
        "the row of the first request"
    );
    // Forge's cookie: named after the sign-in, its token the value, living the pending lifetime,
    // with every attribute; nothing for the product to choose.
    assert_eq!(
        https().render(&token.cookie()).as_str(),
        format!(
            "__Host-aster-forge-pending-sign-in-{}={}; Max-Age=300; Path=/; HttpOnly; SameSite=Lax; \
             Secure",
            token.id(),
            token_of(&token)
        )
    );
    let go = |input| continued(&db, &store, &store.accounts, &token, ALICE, input);
    assert_eq!(
        go(SecondFactorInput::None).await,
        "second_factor_needed",
        "no code: asked again, never completed"
    );
    let wrong = wrong_code(FIXED, T0);
    assert_eq!(go(SecondFactorInput::Totp(&wrong)).await, "rejected");
    let right = raw_code_at(FIXED, T0);
    assert_eq!(
        go(SecondFactorInput::Totp(&right)).await,
        "completed",
        "a wrong code left the sign-in for another try"
    );
    assert_eq!(
        pending_rows(&db, ALICE).await,
        0,
        "completing deleted the row"
    );
    assert_eq!(
        go(SecondFactorInput::Totp(&right)).await,
        "sign_in_again",
        "a completed sign-in can't be replayed"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A continued sign-in whose account lost its TOTP between the requests starts over: no code
/// completes it, and none takes an attempt.
pub(super) async fn a_continued_sign_in_whose_totp_is_gone_starts_over(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget_clock = TestClock::at(T0);
    let one = budget_on(memory(), &budget_clock, 1, 60, "com.example.test.pending").await;
    let wrong = wrong_code(FIXED, T0);
    for input in [SecondFactorInput::None, SecondFactorInput::Totp(&wrong)] {
        adopt_fixed(&db, &store, ALICE).await;
        let alice = account_of(&store, &db, ALICE).await;
        let first = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
        let token = started(&db, &store, &store.accounts, &first).await;
        execute(
            &db,
            &format!("DELETE FROM {TOTP_TABLE} WHERE account_id = {ALICE}"),
        )
        .await;
        let found = store
            .sessions
            .find_pending(CookieHeaders::new(
                &[pending_header(&token).as_str()],
                https(),
            ))
            .await
            .expect("lookup")
            .expect("found");
        let decision = with_transaction(&AuthConnection::new(&db), async |auth| {
            let ContinuedLock::Pending(pending) =
                store.accounts.continue_sign_in(auth, &found).await?
            else {
                panic!("the pending sign-in is current");
            };
            let decision = store.step(pending, input, &one).await?;
            let SignInDecision::SignInAgain(clear) = &decision else {
                panic!("start over: {}", decision.as_str());
            };
            assert_clears(clear, token.id());
            Ok::<_, StepError>(decision.as_str())
        })
        .await
        .expect("the second request");
        assert_eq!(
            decision, "sign_in_again",
            "TOTP gone: start over ({input:?})"
        );
        assert!(
            gone(&store, &token).await,
            "the dead sign-in is gone ({input:?})"
        );
    }
    adopt_fixed(&db, &store, ALICE).await;
    let right = raw_code_at(FIXED, T0);
    assert_eq!(
        verify(&db, &store, ALICE, &one, &right).await,
        SecondFactorOutcome::Accepted,
        "the budget of one attempt is untouched"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A pending sign-in ends with the account's sessions (a password change, "sign out everywhere"),
/// with the account's disabling, and at its expiry: the continuation is refused before any code is
/// read.
pub(super) async fn a_pending_sign_in_ends_with_the_sessions_and_at_its_expiry(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, TestClock::at(T0)).await;
    adopt_fixed(&db, &store, ALICE).await;
    let alice = account_of(&store, &db, ALICE).await;
    let first = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    let right = raw_code_at(FIXED, T0);

    let token = started(&db, &store, &store.accounts, &first).await;
    with_transaction(&AuthConnection::new(&db), async |auth| {
        let mut held = hold(&store.accounts, auth, ALICE).await;
        store.accounts.bump_session_version(&mut held).await
    })
    .await
    .expect("sign out everywhere");
    assert_eq!(
        continued(
            &db,
            &store,
            &store.accounts,
            &token,
            ALICE,
            SecondFactorInput::Totp(&right)
        )
        .await,
        "sign_in_again",
        "the sessions ended after the first factor"
    );
    assert!(
        gone(&store, &token).await,
        "the dead sign-in is gone (version)"
    );
    assert_eq!(
        verify(&db, &store, ALICE, &ample().await, &right).await,
        SecondFactorOutcome::Accepted,
        "the refused continuation spent no code"
    );

    let alice = account_of(&store, &db, ALICE).await;
    let first = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    let token = started(&db, &store, &store.accounts, &first).await;
    execute(
        &db,
        &format!("UPDATE {ACCOUNTS_TABLE} SET status = 'disabled' WHERE id = {ALICE}"),
    )
    .await;
    assert_eq!(
        continued(
            &db,
            &store,
            &store.accounts,
            &token,
            ALICE,
            SecondFactorInput::Totp(&right)
        )
        .await,
        "sign_in_again",
        "the account was disabled after the first factor"
    );
    assert!(
        gone(&store, &token).await,
        "the dead sign-in is gone (disabled)"
    );
    execute(
        &db,
        &format!("UPDATE {ACCOUNTS_TABLE} SET status = 'active' WHERE id = {ALICE}"),
    )
    .await;

    let clock = TestClock::at(T0);
    let dated = accounts_at(&db, clock.clone()).await;
    let token = started(&db, &store, &dated, &first).await;
    clock.advance(lifetime() - 1);
    assert_eq!(
        continued(&db, &store, &dated, &token, ALICE, SecondFactorInput::None).await,
        "second_factor_needed",
        "a second before its expiry"
    );
    clock.advance(1);
    assert_eq!(
        continued(&db, &store, &dated, &token, ALICE, SecondFactorInput::None).await,
        "sign_in_again",
        "at its expiry"
    );
    assert!(
        gone(&store, &token).await,
        "the dead sign-in is gone (expired)"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An account keeps its newest pending sign-ins only: starting one more deletes the oldest.
pub(super) async fn an_account_keeps_its_newest_pending_sign_ins(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, TestClock::at(T0)).await;
    adopt_fixed(&db, &store, ALICE).await;
    let clock = TestClock::at(T0);
    let dated = accounts_at(&db, clock.clone()).await;
    let alice = account_of(&store, &db, ALICE).await;
    let first = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    let mut tokens = Vec::new();
    for _ in 0..=PENDING_SIGN_INS_KEPT {
        tokens.push(started(&db, &store, &dated, &first).await);
        clock.advance(1);
    }
    assert_eq!(
        pending_rows(&db, ALICE).await,
        <i64 as TryFrom<usize>>::try_from(PENDING_SIGN_INS_KEPT).expect("count"),
        "the cap"
    );
    assert_eq!(
        continued(
            &db,
            &store,
            &dated,
            &tokens[0],
            ALICE,
            SecondFactorInput::None
        )
        .await,
        "sign_in_again",
        "the oldest went"
    );
    assert_eq!(
        continued(
            &db,
            &store,
            &dated,
            &tokens[1],
            ALICE,
            SecondFactorInput::None
        )
        .await,
        "second_factor_needed",
        "the next oldest stays"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The cleanup deletes expired pending sign-ins and leaves current ones.
pub(super) async fn the_cleanup_deletes_expired_pending_sign_ins(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, TestClock::at(T0)).await;
    adopt_fixed(&db, &store, ALICE).await;
    let clock = TestClock::at(T0);
    let dated = accounts_at(&db, clock.clone()).await;
    let alice = account_of(&store, &db, ALICE).await;
    let first = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    started(&db, &store, &dated, &first).await;
    clock.advance(lifetime() / 2);
    let current = started(&db, &store, &dated, &first).await;
    let sessions = sessions_at(&db, T0 + lifetime()).await;
    assert_eq!(
        sessions
            .delete_expired(NonZeroU32::new(10).expect("limit"))
            .await
            .expect("cleanup"),
        1,
        "the expired one"
    );
    clock.set(T0 + lifetime());
    assert_eq!(
        continued(
            &db,
            &store,
            &dated,
            &current,
            ALICE,
            SecondFactorInput::None
        )
        .await,
        "second_factor_needed",
        "the current one stays"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The session store, its clock at `seconds`.
async fn sessions_at(db: &DatabaseConnection, seconds: i64) -> Sessions {
    let clock = TestClock::at(seconds);
    let ready = migrate_mfa(db, clock.clone()).await.expect("migrate");
    sessions_on(&ready, clock).await
}

/// The session store over `ready`, verifying tokens with `clock`.
pub(super) async fn sessions_on(ready: &ForgeReady, clock: Arc<dyn TimeSource>) -> Sessions {
    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let domain = || JwtDomain::new("issuer", "local-web").expect("domain");
    Sessions::connect(
        ready,
        SessionTokens::new(JwtVerifier::new(
            JwtKey::hmac(KEY).expect("key"),
            domain(),
            JwtLeeway::secs::<0>(),
            clock,
        ))
        .expect("a key long enough"),
    )
    .await
    .expect("session store")
}

/// A pending sign-in found before its transaction but gone by its lock (a concurrent request
/// completed it, or the cap dropped it) answers `sign_in_again` and signs nobody in, even with a
/// code nobody spent.
pub(super) async fn a_row_gone_after_the_lookup_signs_nobody_in(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    adopt_fixed(&db, &store, ALICE).await;
    let alice = account_of(&store, &db, ALICE).await;
    let first = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    for (round, at) in [("completed", T0 + STEP), ("capped", T0 + 3 * STEP)] {
        clock.set(at);
        let token = started(&db, &store, &store.accounts, &first).await;
        let found = store
            .sessions
            .find_pending(CookieHeaders::new(
                &[pending_header(&token).as_str()],
                https(),
            ))
            .await
            .expect("lookup")
            .expect("found");
        if round == "completed" {
            let code = raw_code_at(FIXED, at);
            assert_eq!(
                continued(
                    &db,
                    &store,
                    &store.accounts,
                    &token,
                    ALICE,
                    SecondFactorInput::Totp(&code)
                )
                .await,
                "completed",
                "the concurrent request completes the sign-in"
            );
        } else {
            for _ in 0..PENDING_SIGN_INS_KEPT {
                started(&db, &store, &store.accounts, &first).await;
            }
        }
        clock.set(at + STEP);
        let unspent = raw_code_at(FIXED, at + STEP);
        assert_eq!(
            continued_from(
                &db,
                &store,
                &store.accounts,
                &found,
                (token.id(), ALICE),
                SecondFactorInput::Totp(&unspent)
            )
            .await,
            "sign_in_again",
            "{round}: the row found before is gone, nobody signs in"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A request carrying several pending sign-in cookies continues the newest it carries: the last
/// in the request (browsers send older cookies first), checked before the older ones.
pub(super) async fn the_newest_pending_cookie_is_checked_first(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = ready_store(&db, TestClock::at(T0)).await;
    adopt_fixed(&db, &store, ALICE).await;
    let alice = account_of(&store, &db, ALICE).await;
    let first = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    let older = started(&db, &store, &store.accounts, &first).await;
    let newer = started(&db, &store, &store.accounts, &first).await;
    let pair = |token: &PendingToken| {
        format!(
            "__Host-aster-forge-pending-sign-in-{}={}",
            token.id(),
            token_of(token)
        )
    };
    for (header, expected) in [
        (format!("{}; {}", pair(&older), pair(&newer)), &newer),
        (format!("{}; {}", pair(&newer), pair(&older)), &older),
    ] {
        let found = store
            .sessions
            .find_pending(CookieHeaders::new(&[header.as_str()], https()))
            .await
            .expect("lookup")
            .expect("a live sign-in");
        assert_eq!(
            continued_from(
                &db,
                &store,
                &store.accounts,
                &found,
                (expected.id(), ALICE),
                SecondFactorInput::None
            )
            .await,
            "second_factor_needed",
            "the last cookie of the request"
        );
    }
    db.close().await.expect("close");
    database.cleanup().await;
}
