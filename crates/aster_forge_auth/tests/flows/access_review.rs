//! Finishing the access review a password reset made due (#689): the review session goes on
//! unrestricted (or still restricted to a due password change), every other session ends, the
//! old pair stops working, and a finish with nothing due, or with a proof made before another
//! finish, writes nothing.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::AccountStoreError;
use aster_forge_auth::accounts::lifecycle::{OtherWaysIn, Reason};
use aster_forge_auth::credentials::{Admission, CredentialAttempt, CredentialOutcome};
use aster_forge_auth::flows::{AccessReviewFinish, AdminOutcome, PasswordChange, PasswordReset};
use aster_forge_auth::sessions::{
    AccessReviewProof, Actor, BearerIssue, BearerSessions, IssuedSession, PasswordChangeProof,
    Refresh, RefreshRefusal, SessionProof, Sessions,
};
use aster_forge_auth::sign_in::{FirstFactor, PasskeyVerification, SignInLock};
use aster_forge_auth::tokens::{AuthTokenPair, Restriction, TokenLifetime};
#[cfg(feature = "mfa")]
use aster_forge_auth::{
    flows::FlowError,
    sessions::PendingToken,
    sign_in::ContinuedLock,
    sign_in::{SecondFactorInput, SignInDecision},
};
use aster_forge_validation::identity::login::LoginIdentifier;

use super::admin::{LIFETIMES, complete, find_account, notices, sessions, sign_in};
use super::admin::{administer, administer_as, temporary_password};
#[cfg(feature = "mfa")]
use super::admin::{budget, mfa, step};

use super::password::change;
#[cfg(feature = "mfa")]
use super::password_others::with_totp;
use super::reset::{confirm_reset, reset_link};
use super::*;

/// The password a reset sets.
const RESET_TO: &str = "the password the reset set";

/// Resets the password of `id` by a mailed link: the first factor that signs the user in.
pub(super) async fn reset(world: &World, flows: &AccountFlows<Hooks>, id: i64) -> FirstFactor {
    let link = reset_link(world, &format!("user{id}@example.com")).await;
    let PasswordReset::Reset(done) = confirm_reset(flows, &link, RESET_TO).await else {
        panic!("a live link resets");
    };
    assert!(find_account(world, id).await.access_review_due());
    done.first_factor()
}

/// Signs in with `factor` (no second factor), as a product does after a reset: the new session.
pub(super) async fn sign_in_by(
    world: &World,
    sessions: &Sessions,
    factor: FirstFactor,
) -> IssuedSession {
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("the account may sign in");
        };
        let signed_in = complete(world, pending).await;
        Ok::<_, AccountStoreError>(sessions.issue_in(signed_in, LIFETIMES).await?.1)
    })
    .await
    .expect("issue")
}

/// What a launcher's sign-in gets.
#[derive(Debug, PartialEq, Eq)]
enum Launcher {
    /// A bearer session.
    Issued,
    /// The passkey's sign-in waits for the access review a reset made due.
    AccessReviewInProgress,
    /// Signed in, but its sessions would be restricted, which a launcher can't act on.
    Restricted(Restriction),
}

/// What a launcher's sign-in of `id` gets (a passkey, both factors).
async fn launcher_sign_in(world: &World, sessions: &Sessions, id: i64) -> Launcher {
    let account = find_account(world, id).await;
    let factor = FirstFactor::passkey(&account, PasskeyVerification::UserVerified);
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let pending = match accounts.lock_first_factor(auth, &factor).await? {
            SignInLock::Pending(pending) => pending,
            SignInLock::AccessReviewInProgress => return Ok(Launcher::AccessReviewInProgress),
            SignInLock::Refused => panic!("the account may sign in"),
        };
        let signed_in = complete(world, pending).await;
        let lifetime = TokenLifetime::secs::<86_400>();
        Ok::<_, AccountStoreError>(
            match sessions
                .issue_bearer_in(signed_in, lifetime, BearerSessions::new::<10>())
                .await?
            {
                BearerIssue::Issued(..) => Launcher::Issued,
                BearerIssue::Restricted(_, restriction) => Launcher::Restricted(restriction),
            },
        )
    })
    .await
    .expect("launcher sign-in")
}

/// The access review's proof of the live session of `token`, as a product builds it per request.
async fn review_proof(sessions: &Sessions, token: &str) -> AccessReviewProof {
    let live = sessions
        .live(token)
        .await
        .expect("live")
        .expect("a live session");
    AccessReviewProof::new(&live).expect("may finish the review")
}

async fn finish_by(
    flows: &AccountFlows<Hooks>,
    sessions: &Sessions,
    proof: &AccessReviewProof,
) -> AccessReviewFinish {
    flows
        .finish_access_review(sessions, proof, LIFETIMES, &"finish")
        .await
        .expect("finish")
}

/// The restriction of the live session of `token`, `None` when it no longer works.
pub(super) async fn restriction_of(sessions: &Sessions, token: &str) -> Option<Restriction> {
    sessions
        .live(token)
        .await
        .expect("live")
        .map(|live| live.restriction())
}

async fn refresh(sessions: &Sessions, pair: &AuthTokenPair) -> Refresh {
    sessions
        .refresh(&pair.refresh_token, LIFETIMES)
        .await
        .expect("refresh")
}

fn finished(audits: &[(AccountEvent, AccountId, String)], id: i64) -> usize {
    audits
        .iter()
        .filter(|(event, account, context)| {
            *event == AccountEvent::AccessReviewFinished
                && account.get() == id
                && context == "finish"
        })
        .count()
}

/// The pairs of `old` (the review session's before the finish, another review session's) no
/// longer work, access or refresh, and presenting their refresh tokens leaves `carried` alone.
async fn old_pairs_are_dead(sessions: &Sessions, old: &[&AuthTokenPair], carried: &AuthTokenPair) {
    for pair in old {
        assert_eq!(
            restriction_of(sessions, &pair.access_token).await,
            None,
            "the old pair no longer works"
        );
        assert!(matches!(
            refresh(sessions, pair).await,
            Refresh::Refused(RefreshRefusal::Ended)
        ));
    }
    assert!(
        sessions
            .live(&carried.access_token)
            .await
            .expect("live")
            .is_some(),
        "the old refresh tokens did not revoke the carried-over session"
    );
}

/// What follows a finish in the review session (41): its new refresh token rotates and stays
/// unrestricted, one audit entry and no mail were written (`audited_before` entries before), and
/// finishing again from the new pair finds nothing to do and writes nothing.
async fn after_the_finish(
    world: &World,
    flows: &AccountFlows<Hooks>,
    sessions: &Sessions,
    carried: &AuthTokenPair,
    audited_before: usize,
) {
    let Refresh::Rotated(rotated) = refresh(sessions, carried).await else {
        panic!("the new refresh token works");
    };
    let rotated = rotated.into_tokens();
    assert_eq!(
        restriction_of(sessions, &rotated.access_token).await,
        Some(Restriction::None),
        "a refresh keeps it unrestricted"
    );
    let audits = world.audits().await;
    assert_eq!(audits.len(), audited_before + 1, "one audit entry");
    assert_eq!(finished(&audits, 41), 1);
    assert_eq!(
        notices(world, "password_changed").await,
        1,
        "the reset's notice only"
    );

    let again = review_proof(sessions, &rotated.access_token).await;
    assert!(matches!(
        Box::pin(finish_by(flows, sessions, &again)).await,
        AccessReviewFinish::NothingToDo
    ));
    assert_eq!(find_account(world, 41).await.session_version().value(), 3);
    assert_eq!(
        restriction_of(sessions, &rotated.access_token).await,
        Some(Restriction::None),
        "the session goes on as it was"
    );
    assert_eq!(finished(&world.audits().await, 41), 1, "audited once");
}

/// The promise of the reset's documentation: reset, sign in (restricted to the review), finish,
/// and the session goes on unrestricted at a new version, with a new pair. The old pair, its
/// refresh token included, no longer works; another review session of the account ends; a
/// launcher, refused while the review was due, now gets its bearer session; the new
/// refresh token keeps it unrestricted; the finish is audited without a mail; a second finish
/// from the carried-over session finds nothing to do.
pub(super) async fn a_finished_review_goes_on_unrestricted(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 41, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let factor = Box::pin(reset(&world, &flows, 41)).await;
    let review = Box::pin(sign_in_by(&world, &sessions, factor)).await;
    let review_session = review.session().clone();
    let review = review.into_tokens();
    let other = Box::pin(sign_in_by(&world, &sessions, factor))
        .await
        .into_tokens();
    for token in [&review.access_token, &other.access_token] {
        assert_eq!(
            restriction_of(&sessions, token).await,
            Some(Restriction::ReviewAccess)
        );
    }
    let live = sessions
        .live(&review.access_token)
        .await
        .expect("live")
        .expect("live");
    assert!(SessionProof::new(&live).is_err(), "not a full session yet");
    assert_eq!(
        Box::pin(launcher_sign_in(&world, &sessions, 41)).await,
        Launcher::AccessReviewInProgress,
        "no launcher while the review is due"
    );
    let audited_before = world.audits().await.len();

    let proof = review_proof(&sessions, &review.access_token).await;
    let AccessReviewFinish::Finished(issued) = Box::pin(finish_by(&flows, &sessions, &proof)).await
    else {
        panic!("a due review finishes");
    };
    assert_eq!(
        issued.session(),
        &review_session,
        "the same session goes on"
    );
    let carried = issued.into_tokens();
    assert_eq!(
        restriction_of(&sessions, &carried.access_token).await,
        Some(Restriction::None),
        "unrestricted"
    );
    let live = sessions
        .live(&carried.access_token)
        .await
        .expect("live")
        .expect("live");
    assert!(SessionProof::new(&live).is_ok(), "a full session now");
    let account = find_account(&world, 41).await;
    assert!(!account.access_review_due(), "stored");
    assert_eq!(
        Box::pin(launcher_sign_in(&world, &sessions, 41)).await,
        Launcher::Issued,
        "the launcher signs in after the review"
    );
    assert_eq!(
        account.session_version().value(),
        3,
        "the reset's version, then the finish's"
    );
    Box::pin(old_pairs_are_dead(&sessions, &[&review, &other], &carried)).await;
    Box::pin(after_the_finish(
        &world,
        &flows,
        &sessions,
        &carried,
        audited_before,
    ))
    .await;
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A password change still due keeps its restriction: the session goes on restricted to it, and
/// the change then lifts it. No flow makes this state today (an administrator's required change
/// ends the review sessions), so it is set directly; the restriction is the account's, not a
/// fixed "none".
pub(super) async fn a_due_password_change_keeps_its_restriction(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 42, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let factor = Box::pin(reset(&world, &flows, 42)).await;
    let review = Box::pin(sign_in_by(&world, &sessions, factor))
        .await
        .into_tokens();
    let proof = review_proof(&sessions, &review.access_token).await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET must_change_password = TRUE WHERE id = 42"
        ))
        .await
        .expect("a change due");
    let AccessReviewFinish::Finished(issued) = Box::pin(finish_by(&flows, &sessions, &proof)).await
    else {
        panic!("a due review finishes");
    };
    let carried = issued.into_tokens();
    assert_eq!(
        restriction_of(&sessions, &carried.access_token).await,
        Some(Restriction::MustChangePassword),
        "the due change keeps its restriction"
    );
    let account = find_account(&world, 42).await;
    assert!(!account.access_review_due());
    assert!(account.must_change_password());
    let live = sessions
        .live(&carried.access_token)
        .await
        .expect("live")
        .expect("live");
    assert!(PasswordChangeProof::new(&live).is_ok());
    assert!(
        AccessReviewProof::new(&live).is_err(),
        "nothing left to review"
    );
    let PasswordChange::Changed(changed) = change(
        &flows,
        &sessions,
        &carried.access_token,
        RESET_TO,
        "the password chosen next",
    )
    .await
    else {
        panic!("the change is made");
    };
    assert_eq!(
        restriction_of(&sessions, &changed.into_tokens().access_token).await,
        Some(Restriction::None)
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// No review due: a full session's proof (`AccessReviewProof` takes one; an unrestricted session
/// never coexists with a due review, since the reset ends every older session) is answered
/// "nothing to do", and nothing is written: the session, its pair and its version stay, and
/// nothing is audited.
pub(super) async fn no_review_due_writes_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 43, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let (token, restriction) = sign_in(&world, &sessions, 43).await;
    assert_eq!(restriction, Restriction::None);
    let proof = review_proof(&sessions, &token).await;
    assert!(matches!(
        Box::pin(finish_by(&flows, &sessions, &proof)).await,
        AccessReviewFinish::NothingToDo
    ));
    assert_eq!(
        restriction_of(&sessions, &token).await,
        Some(Restriction::None),
        "the session goes on with its pair"
    );
    assert_eq!(find_account(&world, 43).await.session_version().value(), 1);
    assert_eq!(finished(&world.audits().await, 43), 0, "nothing audited");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A proof made before a finish of the same session (a retried request, a second tab) is told to
/// sign in again: the finish moved the version, so its old pair no longer works. Nothing more is
/// written, and the carried-over session goes on.
pub(super) async fn a_proof_from_before_a_finish_signs_in_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 44, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let factor = Box::pin(reset(&world, &flows, 44)).await;
    let review = Box::pin(sign_in_by(&world, &sessions, factor))
        .await
        .into_tokens();
    let proof = review_proof(&sessions, &review.access_token).await;
    let AccessReviewFinish::Finished(issued) = Box::pin(finish_by(&flows, &sessions, &proof)).await
    else {
        panic!("a due review finishes");
    };
    assert!(matches!(
        Box::pin(finish_by(&flows, &sessions, &proof)).await,
        AccessReviewFinish::SignInAgain
    ));
    assert_eq!(find_account(&world, 44).await.session_version().value(), 3);
    assert_eq!(finished(&world.audits().await, 44), 1, "audited once");
    assert_eq!(
        restriction_of(&sessions, &issued.into_tokens().access_token).await,
        Some(Restriction::None),
        "the carried-over session goes on"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Two finishes of one review session at once, both waiting for the account's lock (`PostgreSQL`
/// and `MySQL`): exactly one finishes; the other finds the version moved and is told to sign in
/// again. The version moves once, and one audit entry is written.
#[cfg(feature = "database-container-tests")]
pub(super) async fn two_finishes_of_one_review_finish_once(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 45, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let factor = Box::pin(reset(&world, &flows, 45)).await;
    let review = Box::pin(sign_in_by(&world, &sessions, factor))
        .await
        .into_tokens();
    let proof = review_proof(&sessions, &review.access_token).await;
    let mut connections = independent_connections(&database, 3).await;
    let holder = connections.pop().expect("holder");
    let mut waiters = Vec::new();
    let mut tasks = Vec::new();
    for finish_db in connections {
        let ready = ready_on(&finish_db, &world.clock).await;
        let (finishing, _worker) = AccountFlows::new(
            flow_stores(&ready, &finish_db, &world.second_factors),
            world.credentials.clone(),
            world.hooks.clone(),
            policy(PasswordSignIn::Enabled),
            world.mail_wakeup.clone(),
            world.tasks.clone(),
        );
        waiters.push(Session::of(&finish_db).await.unwrap().expect("not SQLite"));
        tasks.push((finishing, finish_db));
    }
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET updated_at = updated_at WHERE id = 45"
        ))
        .await
        .expect("hold the account");
    let handles: Vec<_> = tasks
        .into_iter()
        .map(|(finishing, finish_db)| {
            let (proof, sessions) = (proof.clone(), sessions.clone());
            tokio::spawn(async move {
                let answer = Box::pin(finish_by(&finishing, &sessions, &proof)).await;
                finish_db.close().await.expect("close");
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
    wait_for_lock_waiter(&world.db, &waiters, &mut both, "both finishes wait").await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    let answers = both.await;
    let count = |name: &str| {
        answers
            .iter()
            .filter(|answer| answer.as_str() == name)
            .count()
    };
    assert_eq!(count("finished"), 1, "{answers:?}");
    assert_eq!(count("sign_in_again"), 1, "{answers:?}");
    assert_eq!(
        find_account(&world, 45).await.session_version().value(),
        3,
        "moved once"
    );
    assert_eq!(finished(&world.audits().await, 45), 1, "audited once");
    holder.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A passkey of `id` with user verification (both factors): how someone else who holds a way in
/// signs in during the review window.
async fn passkey(world: &World, id: i64) -> FirstFactor {
    FirstFactor::passkey(
        &find_account(world, id).await,
        PasskeyVerification::UserVerified,
    )
}

/// Whether the account `id` still has its review due, at `version`, with no finish audited.
async fn nothing_finished(world: &World, id: i64, version: u64) {
    let account = find_account(world, id).await;
    assert!(account.access_review_due(), "the review stays due");
    assert_eq!(
        account.session_version().value(),
        version,
        "no session ended"
    );
    assert_eq!(finished(&world.audits().await, id), 0, "nothing audited");
}

/// The first factor of `id`'s password once the product's verifier accepted it and admitted the
/// login, or why the admission refused it (nothing hashed).
pub(super) async fn password_factor(
    world: &World,
    id: i64,
    password: &str,
) -> Result<FirstFactor, Reason> {
    let name = format!("user{id}");
    let outcome = world
        .credentials
        .verify(
            CredentialAttempt {
                identifier: &name,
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
    let CredentialOutcome::Accepted(credential) = outcome else {
        panic!("the password is right");
    };
    match world
        .credentials
        .admit(credential, &world.accounts)
        .await
        .expect("admitted or refused")
    {
        Admission::Admitted(admitted) => Ok(FirstFactor::password(&admitted)),
        Admission::Refused(reason) => Err(reason),
    }
}

/// What `lock_first_factor` decides for `factor`, by name; nothing is written either way (the
/// transaction ends before a second factor).
async fn lock_by(world: &World, factor: FirstFactor) -> &'static str {
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok::<_, AccountStoreError>(match accounts.lock_first_factor(auth, &factor).await? {
            SignInLock::Pending(_) => "pending",
            SignInLock::Refused => "refused",
            SignInLock::AccessReviewInProgress => "access_review_in_progress",
        })
    })
    .await
    .expect("lock")
}

/// While the review a reset made due runs, no sign-in but the reset's opens a session (47,
/// 2026-12-11): a passkey with or without user verification and the password are refused with
/// their own answer, writing nothing, so the reset's session stays the account's only one (a
/// session opened before the reset ended with its version). Once the review is finished they
/// sign in again.
pub(super) async fn no_other_sign_in_while_the_review_is_due(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 46, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let before_factor = passkey(&world, 46).await;
    let before = Box::pin(sign_in_by(&world, &sessions, before_factor))
        .await
        .into_tokens();
    let factor = Box::pin(reset(&world, &flows, 46)).await;
    assert_eq!(
        restriction_of(&sessions, &before.access_token).await,
        None,
        "the reset ended the session from before it"
    );
    let owner = Box::pin(sign_in_by(&world, &sessions, factor))
        .await
        .into_tokens();
    let audited = world.audits().await.len();
    let account = find_account(&world, 46).await;
    let others = [
        FirstFactor::passkey(&account, PasskeyVerification::UserVerified),
        FirstFactor::passkey(&account, PasskeyVerification::PresenceOnly),
    ];
    for other in others {
        assert_eq!(
            Box::pin(lock_by(&world, other)).await,
            "access_review_in_progress",
            "{other:?}"
        );
    }
    // A password's admission refuses it by the same rule, before any hash.
    assert_eq!(
        Box::pin(password_factor(&world, 46, RESET_TO)).await,
        Err(Reason::AccessReviewInProgress)
    );
    nothing_finished(&world, 46, 2).await;
    assert_eq!(world.audits().await.len(), audited, "nothing audited");
    assert_eq!(
        restriction_of(&sessions, &owner.access_token).await,
        Some(Restriction::ReviewAccess),
        "the reset's session goes on"
    );

    let proof = review_proof(&sessions, &owner.access_token).await;
    assert!(matches!(
        Box::pin(finish_by(&flows, &sessions, &proof)).await,
        AccessReviewFinish::Finished(_)
    ));
    let account = find_account(&world, 46).await;
    let others = [
        FirstFactor::passkey(&account, PasskeyVerification::UserVerified),
        Box::pin(password_factor(&world, 46, RESET_TO))
            .await
            .expect("admitted after the review"),
    ];
    for other in others {
        assert_eq!(
            Box::pin(lock_by(&world, other)).await,
            "pending",
            "{other:?} after the review"
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

#[cfg(feature = "mfa")]
/// Sets the access review of `id` due in place, without the reset's version move: the state a
/// session or a pending sign-in opened another way would meet if one survived the reset. No flow
/// makes it; it shows that the origin, not the version, keeps such a session out.
async fn make_review_due(world: &World, id: i64) {
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET access_review_due = TRUE WHERE id = {id}"
        ))
        .await
        .expect("review due");
}

#[cfg(feature = "mfa")]
/// A sign-in opened another way stays another way's through its second factor (the pending row
/// and the session keep `opened_by_reset` false). No flow lets one meet a due review, so either
/// meeting one is a Forge bug (`LifecycleMismatch`), and nothing is written: a pending TOTP
/// sign-in continued while a review is due keeps its row (it expires), and a session it
/// completed before finishes nothing.
pub(super) async fn a_sign_in_opened_otherwise_stays_so(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 49, "proven", "active").await;
    with_totp(&world, 49).await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let one_factor = FirstFactor::passkey(
        &find_account(&world, 49).await,
        PasskeyVerification::PresenceOnly,
    );
    let completed = Box::pin(sign_in_by_with_code(&world, &sessions, one_factor)).await;
    let waiting = Box::pin(start_pending(&world, one_factor)).await;
    make_review_due(&world, 49).await;

    let found = sessions
        .find_pending(CookieHeaders::new(
            &[pending_header(&waiting).as_str()],
            https(),
        ))
        .await
        .expect("lookup")
        .expect("the pending sign-in");
    let accounts = world.accounts.clone();
    let continued = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok::<_, AccountStoreError>(match accounts.continue_sign_in(auth, &found).await? {
            ContinuedLock::Pending(_) => "pending",
            ContinuedLock::SignInAgain(_) => "sign_in_again",
        })
    })
    .await;
    assert!(
        matches!(continued, Err(AccountStoreError::LifecycleMismatch)),
        "{continued:?}"
    );
    assert!(
        sessions
            .find_pending(CookieHeaders::new(
                &[pending_header(&waiting).as_str()],
                https()
            ))
            .await
            .expect("lookup")
            .is_some(),
        "nothing written: the row stays until it expires"
    );

    let proof = review_proof(&sessions, &completed.access_token).await;
    assert!(matches!(
        Box::pin(flows.finish_access_review(&sessions, &proof, LIFETIMES, &"finish")).await,
        Err(FlowError::LifecycleMismatch)
    ));
    nothing_finished(&world, 49, 1).await;
    assert_eq!(
        restriction_of(&sessions, &completed.access_token).await,
        Some(Restriction::None),
        "the session is as it was (opened before the review was made due)"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A second reset moves the review to its own session: the first reset's session ended with the
/// version (`SignInAgain`), a passkey sign-in after the second reset is refused, and the second
/// reset's session finishes.
pub(super) async fn a_second_reset_moves_the_review_to_its_session(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 47, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let first = Box::pin(reset(&world, &flows, 47)).await;
    let first = Box::pin(sign_in_by(&world, &sessions, first))
        .await
        .into_tokens();
    let first_proof = review_proof(&sessions, &first.access_token).await;
    let second = Box::pin(reset(&world, &flows, 47)).await;
    let second = Box::pin(sign_in_by(&world, &sessions, second))
        .await
        .into_tokens();
    let other_factor = passkey(&world, 47).await;
    assert_eq!(
        Box::pin(lock_by(&world, other_factor)).await,
        "access_review_in_progress",
        "the second review keeps other sign-ins out too"
    );
    assert!(matches!(
        Box::pin(finish_by(&flows, &sessions, &first_proof)).await,
        AccessReviewFinish::SignInAgain
    ));
    nothing_finished(&world, 47, 3).await;
    let proof = review_proof(&sessions, &second.access_token).await;
    assert!(matches!(
        Box::pin(finish_by(&flows, &sessions, &proof)).await,
        AccessReviewFinish::Finished(_)
    ));
    assert_eq!(finished(&world.audits().await, 47), 1);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

#[cfg(feature = "mfa")]
/// The RFC 6238 code (SHA-1, 6 digits, 30-second steps) of the raw `key` at `unix`.
fn totp_code(key: &[u8], unix: i64) -> String {
    let step = u64::try_from(unix / 30).expect("after 1970");
    let tag = aster_forge_crypto::hmac_sign(
        aster_forge_crypto::HmacAlgorithm::Sha1,
        key,
        &step.to_be_bytes(),
    )
    .expect("key");
    let digest = tag.as_bytes();
    let offset = usize::from(digest.last().expect("a digest") & 0x0f);
    let window = digest.get(offset..offset + 4).expect("within the digest");
    let binary = u32::from_be_bytes(window.try_into().expect("four bytes")) & 0x7fff_ffff;
    format!("{:06}", binary % 1_000_000)
}

#[cfg(feature = "mfa")]
/// `factor` on an account with TOTP: the code is asked for, and the sign-in waits in its pending
/// row.
async fn start_pending(world: &World, factor: FirstFactor) -> PendingToken {
    let (store, budget, accounts) = (mfa(world), budget(world).await, world.accounts.clone());
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("the account may sign in");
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
/// The reset's first factor on an account with TOTP: the code is asked for, the sign-in waits in
/// its pending row, and the session the code completes is still the reset's.
async fn sign_in_by_with_code(
    world: &World,
    sessions: &Sessions,
    factor: FirstFactor,
) -> AuthTokenPair {
    let (store, budget, accounts) = (mfa(world), budget(world).await, world.accounts.clone());
    let token = Box::pin(start_pending(world, factor)).await;
    let found = sessions
        .find_pending(CookieHeaders::new(
            &[pending_header(&token).as_str()],
            https(),
        ))
        .await
        .expect("lookup")
        .expect("the pending sign-in");
    let code = totp_code(b"12345678901234567890", T0);
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let ContinuedLock::Pending(pending) = accounts.continue_sign_in(auth, &found).await? else {
            panic!("the sign-in continues");
        };
        // Continued at the `Flow` stage: the product's email-code answer, then the code.
        let (flows, _worker) = world.flows();
        let email_codes = flows
            .email_codes_in(&pending, &"sign-in")
            .await
            .expect("email codes");
        let SignInDecision::Completed(signed_in) = store
            .second_factor_in(
                pending,
                SecondFactorInput::Totp(&code),
                &budget,
                &email_codes,
            )
            .await
            .expect("second factor")
        else {
            panic!("the code completes it");
        };
        // Signed in: the sign-in's cookie cleared, by the name it was found with.
        let cleared: Vec<String> = signed_in
            .cookies
            .iter()
            .map(|intent| https().render(intent).as_str().to_owned())
            .collect();
        assert_eq!(
            cleared,
            [format!(
                "__Host-aster-forge-pending-sign-in-{}=; Max-Age=0; Path=/; HttpOnly; \
                 SameSite=Lax; Secure",
                token.id()
            )]
        );
        Ok::<_, AccountStoreError>(sessions.issue_in(signed_in.answer, LIFETIMES).await?.1)
    })
    .await
    .expect("issue")
    .into_tokens()
}

#[cfg(feature = "mfa")]
/// The reset's sign-in that waits for its TOTP code between two requests keeps being the
/// reset's (the pending row carries it): its session finishes the review.
pub(super) async fn a_reset_sign_in_waiting_for_its_code_stays_the_resets(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 48, "proven", "active").await;
    with_totp(&world, 48).await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let factor = Box::pin(reset(&world, &flows, 48)).await;
    let owner = Box::pin(sign_in_by_with_code(&world, &sessions, factor)).await;
    let proof = review_proof(&sessions, &owner.access_token).await;
    assert!(matches!(
        Box::pin(finish_by(&flows, &sessions, &proof)).await,
        AccessReviewFinish::Finished(_)
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An administrator's temporary password ends a due review (47, #689): the administrator vouches
/// for the account. Every session ends, the reset's included; the owner signs in with the
/// temporary password, restricted to the password change and not to the review; the end of the
/// review is audited with the administrator as the actor. Any other change that ends the
/// sessions (here "sign out everywhere") leaves the review due: the reset's session ends and
/// other sign-ins stay refused, so the owner resets again.
pub(super) async fn a_temporary_password_ends_the_review(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    for id in [51, 52, 53] {
        seed(&world.db, id, "proven", "active").await;
    }
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let (admin, _) = sign_in(&world, &sessions, 53).await;
    let admin = sessions.live(&admin).await.expect("live").expect("live");
    let admin = SessionProof::new(&admin).expect("a full session");
    let factor = Box::pin(reset(&world, &flows, 51)).await;
    let review = Box::pin(sign_in_by(&world, &sessions, factor))
        .await
        .into_tokens();
    let proof = review_proof(&sessions, &review.access_token).await;
    let hash = temporary_password(&world).await;
    let temporary = AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep);
    assert_eq!(
        Box::pin(administer_as(
            &world,
            &flows,
            &Actor::Session(&admin),
            51,
            temporary
        ))
        .await,
        (AdminOutcome::Done, true)
    );
    let account = find_account(&world, 51).await;
    assert!(!account.access_review_due(), "the review ended");
    assert!(account.must_change_password());
    assert_eq!(restriction_of(&sessions, &review.access_token).await, None);
    assert!(matches!(
        Box::pin(finish_by(&flows, &sessions, &proof)).await,
        AccessReviewFinish::SignInAgain
    ));
    let password = Box::pin(password_factor(&world, 51, "temporary one"))
        .await
        .expect("admitted");
    let signed_in = Box::pin(sign_in_by(&world, &sessions, password))
        .await
        .into_tokens();
    assert_eq!(
        restriction_of(&sessions, &signed_in.access_token).await,
        Some(Restriction::MustChangePassword),
        "the password change, not the review"
    );
    let audited: Vec<_> = world
        .audits()
        .await
        .into_iter()
        .filter(|(_, _, context)| context == "admin")
        .map(|(event, actor, _)| (event, actor.get()))
        .collect();
    assert_eq!(
        audited,
        [
            (
                AccountEvent::Administered(AdminAction::TemporaryPassword),
                53
            ),
            (AccountEvent::AccessReviewFinished, 53),
        ],
        "the administrator ended it"
    );

    let factor = Box::pin(reset(&world, &flows, 52)).await;
    let review = Box::pin(sign_in_by(&world, &sessions, factor))
        .await
        .into_tokens();
    assert_eq!(
        Box::pin(administer(&world, &flows, 52, AdminChange::EndSessions)).await,
        (AdminOutcome::Done, false)
    );
    assert_eq!(restriction_of(&sessions, &review.access_token).await, None);
    nothing_finished(&world, 52, 3).await;
    assert_eq!(
        Box::pin(password_factor(&world, 52, RESET_TO)).await,
        Err(Reason::AccessReviewInProgress),
        "reset again"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
