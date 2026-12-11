//! Finishing the access review a password reset made due (#689): the review session goes on
//! unrestricted (or still restricted to a due password change), every other session ends, the
//! old pair stops working, and a finish with nothing due, or with a proof made before another
//! finish, writes nothing.

use aster_forge_auth::accounts::AccountStoreError;
use aster_forge_auth::flows::{AccessReviewFinish, PasswordChange, PasswordReset};
use aster_forge_auth::sessions::{
    AccessReviewProof, BearerIssue, BearerSessions, IssuedSession, PasswordChangeProof, Refresh,
    RefreshRefusal, SessionProof, Sessions,
};
use aster_forge_auth::sign_in::{
    FirstFactor, PasskeyVerification, SecondFactorInput, SignInDecision, SignInLock,
};
use aster_forge_auth::tokens::{AuthTokenPair, Restriction, TokenLifetime};

use super::admin::{LIFETIMES, budget, find_account, mfa, notices, sessions, sign_in, step};
use super::password::change;
use super::reset::{confirm_reset, reset_link};
use super::*;

/// The password a reset sets.
const RESET_TO: &str = "the password the reset set";

/// Resets the password of `id` by a mailed link: the first factor that signs the user in.
async fn reset(world: &World, flows: &AccountFlows<Hooks>, id: i64) -> FirstFactor {
    let link = reset_link(world, &format!("user{id}@example.com")).await;
    let PasswordReset::Reset(done) = confirm_reset(flows, &link, RESET_TO).await else {
        panic!("a live link resets");
    };
    assert!(find_account(world, id).await.access_review_due());
    done.first_factor()
}

/// Signs in with `factor` (no second factor), as a product does after a reset: the new session.
async fn sign_in_by(world: &World, sessions: &Sessions, factor: FirstFactor) -> IssuedSession {
    let (store, budget, accounts) = (mfa(world), budget(world).await, world.accounts.clone());
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("the account may sign in");
        };
        let SignInDecision::Completed(signed_in) =
            step(world, &store, pending, SecondFactorInput::None, &budget)
                .await
                .expect("second factor")
        else {
            panic!("no second factor");
        };
        Ok::<_, AccountStoreError>(sessions.issue_in(signed_in, LIFETIMES).await?.1)
    })
    .await
    .expect("issue")
}

/// What a launcher's sign-in of `id` gets (a passkey, both factors): a bearer session (`None`),
/// or the restriction that refuses it.
async fn launcher_sign_in(world: &World, sessions: &Sessions, id: i64) -> Option<Restriction> {
    let account = find_account(world, id).await;
    let factor = FirstFactor::passkey(&account, PasskeyVerification::UserVerified);
    let (store, budget, accounts) = (mfa(world), budget(world).await, world.accounts.clone());
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let SignInLock::Pending(pending) = accounts.lock_first_factor(auth, &factor).await? else {
            panic!("the account may sign in");
        };
        let SignInDecision::Completed(signed_in) =
            step(world, &store, pending, SecondFactorInput::None, &budget)
                .await
                .expect("second factor")
        else {
            panic!("a passkey with user verification signs in");
        };
        let lifetime = TokenLifetime::secs::<86_400>();
        Ok::<_, AccountStoreError>(
            match sessions
                .issue_bearer_in(signed_in, lifetime, BearerSessions::new::<10>())
                .await?
            {
                BearerIssue::Issued(..) => None,
                BearerIssue::Restricted(_, restriction) => Some(restriction),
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
async fn restriction_of(sessions: &Sessions, token: &str) -> Option<Restriction> {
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
        Some(Restriction::ReviewAccess),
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
        None,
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
            flow_stores(&ready, &finish_db),
            world.credentials.clone(),
            world.hooks.clone(),
            policy(PasswordSignIn::Enabled),
            world.mail_wakeup.clone(),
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
