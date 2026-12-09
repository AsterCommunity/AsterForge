//! The second-factor step of a sign-in (`MfaStore::second_factor_in`): what each first factor
//! needs on an account with and without TOTP, under the account's lock.

use aster_forge_auth::accounts::{
    Account, AccountStoreError, FirstFactor, InPlace, NoSecondFactors, NoSecondFactorsError,
    PasskeyVerification, ReverifyInput, ReverifyLock, SecondFactorInput, SessionProof, SignInLock,
};
use aster_forge_auth::accounts::{SessionTokens, Sessions};
use aster_forge_auth::mfa::SignInDecision;
use aster_forge_auth::{
    JwtDomain, JwtKey, JwtLeeway, JwtSigner, JwtVerifier, RandomIdSource, TokenLifetime,
    TokenLifetimes,
};

use super::*;

/// What a test transaction can fail with.
#[derive(Debug)]
enum StepError {
    Database(aster_forge_db::DbError),
    Accounts(AccountStoreError),
    Mfa(MfaStoreError),
}

impl From<aster_forge_db::DbError> for StepError {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Database(error)
    }
}

impl From<AccountStoreError> for StepError {
    fn from(error: AccountStoreError) -> Self {
        Self::Accounts(error)
    }
}

impl From<MfaStoreError> for StepError {
    fn from(error: MfaStoreError) -> Self {
        Self::Mfa(error)
    }
}

impl std::fmt::Display for StepError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => write!(formatter, "database: {error}"),
            Self::Accounts(error) => write!(formatter, "accounts: {error}"),
            Self::Mfa(error) => write!(formatter, "mfa: {error}"),
        }
    }
}

/// A sign-in by `first` with `input`, in one committed transaction: the decision's name, or
/// `refused` when the account's lock refused the first factor.
async fn sign_in(
    db: &DatabaseConnection,
    store: &Stores,
    first: &FirstFactor,
    input: SecondFactorInput<'_>,
    budget: &SecondFactorBudget,
) -> &'static str {
    with_transaction(&AuthConnection::new(db), async |auth| {
        let SignInLock::Pending(pending) = store.accounts.lock_first_factor(auth, first).await?
        else {
            return Ok::<_, StepError>("refused");
        };
        let decision = store
            .mfa
            .second_factor_in(pending.advance::<Mfa>(), input, budget)
            .await?;
        if let SignInDecision::Completed(signed_in) = &decision {
            assert_eq!(
                signed_in.held().account().id(),
                first.account(),
                "the account signed in is the one locked"
            );
        }
        Ok(decision.as_str())
    })
    .await
    .expect("sign-in")
}

async fn account(store: &Stores, db: &DatabaseConnection, id: AccountId) -> Account {
    store
        .accounts
        .find_in(db, id)
        .await
        .expect("read")
        .expect("seeded")
}

/// On an account with TOTP every first factor needs a code or a recovery code, except a passkey
/// asserted with user verification; a recorded first factor needs one as well.
pub(super) async fn a_totp_account_needs_its_second_factor(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    adopt_fixed(&db, &store, ALICE).await;
    let codes = in_txn!(store, &db, ALICE, |auth| store
        .replace_recovery_codes_in(auth, RecoveryCodeCount::new::<2>()))
    .expect("codes");
    let recovery = codes.codes()[0].to_owned();
    let alice = account(&store, &db, ALICE).await;
    let one_factor = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    let both = FirstFactor::passkey(&alice, PasskeyVerification::UserVerified);
    let recorded = FirstFactor::from_mfa_flow(alice.id(), alice.session_version());

    assert_eq!(
        sign_in(&db, &store, &one_factor, SecondFactorInput::None, &budget).await,
        "second_factor_needed",
        "a first factor alone, TOTP active: the code is asked for"
    );
    assert_eq!(
        sign_in(&db, &store, &recorded, SecondFactorInput::None, &budget).await,
        "second_factor_needed",
        "a recorded first factor alone, TOTP active"
    );
    assert_eq!(
        sign_in(&db, &store, &both, SecondFactorInput::None, &budget).await,
        "completed",
        "a passkey with user verification counts as both factors"
    );
    let wrong = wrong_code(FIXED, T0);
    assert_eq!(
        sign_in(
            &db,
            &store,
            &one_factor,
            SecondFactorInput::Totp(&wrong),
            &budget
        )
        .await,
        "rejected",
        "a wrong code"
    );
    let right = raw_code_at(FIXED, T0);
    assert_eq!(
        sign_in(
            &db,
            &store,
            &one_factor,
            SecondFactorInput::Totp(&right),
            &budget
        )
        .await,
        "completed",
        "a first factor and the code"
    );
    assert_eq!(
        sign_in(
            &db,
            &store,
            &recorded,
            SecondFactorInput::Totp(&right),
            &budget
        )
        .await,
        "rejected",
        "the spent code does not sign in again"
    );
    clock.advance(STEP);
    let next = raw_code_at(FIXED, T0 + STEP);
    assert_eq!(
        sign_in(
            &db,
            &store,
            &recorded,
            SecondFactorInput::Totp(&next),
            &budget
        )
        .await,
        "completed",
        "a recorded first factor and the next code"
    );
    assert_eq!(
        sign_in(
            &db,
            &store,
            &recorded,
            SecondFactorInput::RecoveryCode(&recovery),
            &budget
        )
        .await,
        "completed",
        "a recorded first factor and a recovery code"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// On an account without TOTP a first factor alone signs in (a staged enrolment is no second
/// factor yet), but a first factor recorded for a second-factor step never does on its own.
pub(super) async fn a_recorded_first_factor_never_signs_in_alone(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let budget = ample().await;
    let bob = account(&store, &db, BOB).await;
    let one_factor = FirstFactor::passkey(&bob, PasskeyVerification::PresenceOnly);
    let recorded = FirstFactor::from_mfa_flow(bob.id(), bob.session_version());

    assert_eq!(
        sign_in(&db, &store, &recorded, SecondFactorInput::None, &budget).await,
        "second_factor_needed",
        "a recorded first factor alone, no second factor: never signed in"
    );
    assert_eq!(
        sign_in(&db, &store, &one_factor, SecondFactorInput::None, &budget).await,
        "completed",
        "no second factor: the first factor signs in"
    );
    stage(&db, &store, BOB).await;
    assert_eq!(
        sign_in(&db, &store, &one_factor, SecondFactorInput::None, &budget).await,
        "completed",
        "a staged enrolment is no second factor yet"
    );
    assert_eq!(
        sign_in(&db, &store, &recorded, SecondFactorInput::None, &budget).await,
        "second_factor_needed",
        "still not with a staged enrolment"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A spent budget answers `limited` without checking the code, and a version that moved refuses
/// before any second factor is read.
pub(super) async fn the_step_keeps_the_budget_and_the_version(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    adopt_fixed(&db, &store, ALICE).await;
    let alice = account(&store, &db, ALICE).await;
    let one_factor = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    let budget_clock = TestClock::at(T0);
    let tight = budget_on(
        memory(),
        &budget_clock,
        1,
        60,
        "com.example.test.mfa-sign-in",
    )
    .await;
    let wrong = wrong_code(FIXED, T0);
    assert_eq!(
        sign_in(
            &db,
            &store,
            &one_factor,
            SecondFactorInput::Totp(&wrong),
            &tight
        )
        .await,
        "rejected"
    );
    let right = raw_code_at(FIXED, T0);
    assert_eq!(
        sign_in(
            &db,
            &store,
            &one_factor,
            SecondFactorInput::Totp(&right),
            &tight
        )
        .await,
        "limited",
        "the budget is spent: the right code is not checked"
    );
    assert_eq!(
        verify(&db, &store, ALICE, &ample().await, &right).await,
        SecondFactorOutcome::Accepted,
        "and was not spent"
    );

    let stale = FirstFactor::from_mfa_flow(alice.id(), alice.session_version());
    execute(
        &db,
        &format!(
            "UPDATE {ACCOUNTS_TABLE} SET session_version = session_version + 1 WHERE id = {ALICE}"
        ),
    )
    .await;
    clock.advance(STEP);
    let next = raw_code_at(FIXED, T0 + STEP);
    assert_eq!(
        sign_in(
            &db,
            &store,
            &stale,
            SecondFactorInput::Totp(&next),
            &ample().await
        )
        .await,
        "refused",
        "sessions ended after the first factor"
    );
    assert_eq!(
        verify(&db, &store, ALICE, &ample().await, &next).await,
        SecondFactorOutcome::Accepted,
        "the refused sign-in spent no code"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A pending sign-in dropped without its second-factor step completes nothing: the transaction
/// commits no write, and the next sign-in still asks for the code.
pub(super) async fn a_dropped_pending_sign_in_completes_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    adopt_fixed(&db, &store, ALICE).await;
    let alice = account(&store, &db, ALICE).await;
    let one_factor = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);
    let factor_row = format!("SELECT last_used_step FROM {TOTP_TABLE} WHERE account_id = {ALICE}");
    let before: Option<Option<i64>> = scalar(&db, &factor_row).await;
    let account_before = account(&store, &db, ALICE).await;

    let dropped = with_transaction(&AuthConnection::new(&db), async |auth| {
        let lock = store.accounts.lock_first_factor(auth, &one_factor).await?;
        let pending = matches!(lock, SignInLock::Pending(_));
        drop(lock);
        Ok::<_, StepError>(pending)
    })
    .await
    .expect("commit");
    assert!(dropped, "the first factor counted");
    assert_eq!(
        scalar::<Option<i64>>(&db, &factor_row).await,
        before,
        "no step spent"
    );
    assert_eq!(
        account(&store, &db, ALICE).await,
        account_before,
        "the account row is unchanged"
    );
    assert_eq!(
        sign_in(
            &db,
            &store,
            &one_factor,
            SecondFactorInput::None,
            &ample().await
        )
        .await,
        "second_factor_needed",
        "the next sign-in still asks for the code"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A product with Forge's second-factor tables cannot complete sign-ins without them, whatever
/// set its component verified: the catalog decides, not the `ForgeReady`.
pub(super) async fn no_second_factors_is_refused_with_the_mfa_tables(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    adopt_fixed(&db, &store, ALICE).await;
    let ready = migrate_mfa(&db, clock.clone()).await.expect("migrate");
    assert!(
        matches!(
            NoSecondFactors::connect(&ready).await,
            Err(NoSecondFactorsError::SecondFactorsMigrated)
        ),
        "a ready with the MFA tables"
    );
    let accounts_only = aster_forge_db::schema::verify(
        &db,
        AccountStore::tables(),
        aster_forge_db::clock::Clock::new(clock),
    )
    .await
    .expect("the account table is there");
    assert!(
        matches!(
            NoSecondFactors::connect(&accounts_only).await,
            Err(NoSecondFactorsError::SecondFactorsMigrated)
        ),
        "a role that verified only the account table, on a database with TOTP"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// An unrestricted session of `account`, signed in now with a passkey with user verification
/// (both factors), issued the real way.
async fn session_of(db: &DatabaseConnection, store: &Stores, account: &Account) -> SessionProof {
    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let domain = || JwtDomain::new("issuer", "local-web").expect("domain");
    // The account store of these tests reads the system clock, so the session's rows and tokens
    // do too.
    let system: Arc<dyn TimeSource> = Arc::new(aster_forge_utils::time::SystemClock);
    let ready = migrate_mfa(db, system.clone()).await.expect("migrate");
    let sessions = Sessions::connect(
        &ready,
        SessionTokens::new(
            JwtSigner::new(
                JwtKey::hmac(KEY).expect("key"),
                domain(),
                Arc::new(RandomIdSource),
            ),
            JwtVerifier::new(
                JwtKey::hmac(KEY).expect("key"),
                domain(),
                JwtLeeway::secs::<0>(),
                system,
            ),
        )
        .expect("one key and domain"),
    )
    .await
    .expect("session store");
    let factor = FirstFactor::passkey(account, PasskeyVerification::UserVerified);
    let budget = ample().await;
    let issued = with_transaction(&AuthConnection::new(db), async |auth| {
        let SignInLock::Pending(pending) = store.accounts.lock_first_factor(auth, &factor).await?
        else {
            panic!("the account may sign in");
        };
        let SignInDecision::Completed(signed_in) = store
            .mfa
            .second_factor_in(pending.advance::<Mfa>(), SecondFactorInput::None, &budget)
            .await?
        else {
            panic!("a passkey with user verification signs in");
        };
        let (_, issued) = sessions
            .issue_in(
                signed_in,
                TokenLifetimes {
                    access: TokenLifetime::secs::<60>(),
                    refresh: TokenLifetime::secs::<600>(),
                },
            )
            .await?;
        Ok::<_, StepError>(issued)
    })
    .await
    .expect("issue");
    let live = sessions
        .live(&issued.into_tokens().access_token)
        .await
        .expect("read")
        .expect("live");
    SessionProof::new(&live).expect("a session proof")
}

/// A confirmation in place with `input`, in one committed transaction on `budget`: the decision's
/// name (`reverified` when it completed), or `refused` when the account's lock refused the
/// session.
async fn reverify(
    db: &DatabaseConnection,
    store: &Stores,
    session: &SessionProof,
    input: ReverifyInput<'_>,
    budget: &SecondFactorBudget,
) -> &'static str {
    with_transaction(&AuthConnection::new(db), async |auth| {
        let ReverifyLock::Pending(pending) = store.accounts.reverify(auth, session).await? else {
            return Ok::<_, StepError>("refused");
        };
        let decision: SignInDecision<'_, InPlace> = store
            .mfa
            .second_factor_in(pending.advance::<Mfa>(), input, budget)
            .await?;
        Ok(match decision {
            SignInDecision::Completed(reverified) => {
                assert_eq!(
                    reverified.held().account().id(),
                    session.account(),
                    "the account locked"
                );
                assert_eq!(
                    reverified.session(),
                    session.session(),
                    "the proof's session"
                );
                "reverified"
            }
            other => other.as_str(),
        })
    })
    .await
    .expect("reverify")
}

/// On an account with TOTP the live session is one factor and the code the other: the code alone
/// confirms, and so does a passkey with user verification. A password alone (or a passkey with
/// presence only, the same one factor) asks for the code; a recovery code, which is for a lost
/// device, confirms nothing and is not spent; a spent budget answers without checking the code.
pub(super) async fn reverify_takes_the_code_on_a_totp_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    adopt_fixed(&db, &store, ALICE).await;
    let codes = in_txn!(store, &db, ALICE, |auth| store
        .replace_recovery_codes_in(auth, RecoveryCodeCount::new::<2>()))
    .expect("codes");
    let recovery = codes.codes()[0].to_owned();
    let alice = account(&store, &db, ALICE).await;
    let session = session_of(&db, &store, &alice).await;
    let budget = ample().await;
    let one_factor = FirstFactor::passkey(&alice, PasskeyVerification::PresenceOnly);

    assert_eq!(
        reverify(
            &db,
            &store,
            &session,
            ReverifyInput::FirstFactor(&one_factor),
            &budget
        )
        .await,
        "second_factor_needed",
        "a password alone does not confirm a TOTP account"
    );
    assert_eq!(
        reverify(
            &db,
            &store,
            &session,
            ReverifyInput::Totp(&recovery),
            &budget
        )
        .await,
        "rejected",
        "a recovery code does not confirm"
    );
    assert_eq!(
        store
            .status(ALICE)
            .await
            .expect("status")
            .recovery_codes_remaining,
        2,
        "and is not spent"
    );
    let right = raw_code_at(FIXED, T0);
    assert_eq!(
        reverify(&db, &store, &session, ReverifyInput::Totp(&right), &budget).await,
        "reverified",
        "the code alone confirms"
    );
    let both = FirstFactor::passkey(&alice, PasskeyVerification::UserVerified);
    assert_eq!(
        reverify(
            &db,
            &store,
            &session,
            ReverifyInput::FirstFactor(&both),
            &budget
        )
        .await,
        "reverified",
        "a passkey with user verification confirms"
    );

    let budget_clock = TestClock::at(T0);
    let tight = budget_on(
        memory(),
        &budget_clock,
        1,
        60,
        "com.example.test.mfa-reverify",
    )
    .await;
    clock.advance(STEP);
    let wrong = wrong_code(FIXED, T0 + STEP);
    assert_eq!(
        reverify(&db, &store, &session, ReverifyInput::Totp(&wrong), &tight).await,
        "rejected",
        "a wrong code"
    );
    let next = raw_code_at(FIXED, T0 + STEP);
    assert_eq!(
        reverify(&db, &store, &session, ReverifyInput::Totp(&next), &tight).await,
        "limited",
        "the budget is spent: the code is not checked"
    );
    assert_eq!(
        verify(&db, &store, ALICE, &ample().await, &next).await,
        SecondFactorOutcome::Accepted,
        "and was not spent"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// On an account without a second factor a password (or a passkey) confirms, and a code is
/// refused: there is no TOTP to check it against.
pub(super) async fn reverify_without_totp_takes_a_first_factor(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = TestClock::at(T0);
    let store = ready_store(&db, clock.clone()).await;
    let bob = account(&store, &db, BOB).await;
    let session = session_of(&db, &store, &bob).await;
    let budget = ample().await;
    let one_factor = FirstFactor::passkey(&bob, PasskeyVerification::PresenceOnly);
    assert_eq!(
        reverify(
            &db,
            &store,
            &session,
            ReverifyInput::FirstFactor(&one_factor),
            &budget
        )
        .await,
        "reverified",
        "a password confirms an account without TOTP"
    );
    assert_eq!(
        reverify(
            &db,
            &store,
            &session,
            ReverifyInput::Totp(&raw_code_at(FIXED, T0)),
            &budget
        )
        .await,
        "rejected",
        "a code on an account without TOTP"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
