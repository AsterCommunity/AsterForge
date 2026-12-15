//! The access review's finish carries the review session over (#689): it goes on unrestricted, or
//! still restricted to a due password change, with a new pair; the old pairs stop working.

use aster_forge_auth::flows::PasswordChange;
use aster_forge_auth::sessions::{PasswordChangeProof, Refresh, RefreshRefusal};

use super::super::admin::notices;
use super::super::password::change;
use super::*;

async fn refresh(sessions: &Sessions, pair: &AuthTokenPair) -> Refresh {
    sessions
        .refresh(&pair.refresh_token, LIFETIMES)
        .await
        .expect("refresh")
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
pub(in super::super) async fn a_finished_review_goes_on_unrestricted(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 41, "proven", "active").await;
    let sessions = sessions(&world).await;
    let (flows, _worker) = world.flows();
    let factor = Box::pin(reset(&world, &flows, 41)).await;
    let review = Box::pin(sign_in_by(&world, &sessions, factor)).await;
    let review_session = review.session().clone();
    let review = handed_over(&sessions, review, 41, Restriction::ReviewAccess).await;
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
    let carried = handed_over(&sessions, issued, 41, Restriction::None).await;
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
pub(in super::super) async fn a_due_password_change_keeps_its_restriction(backend: Backend) {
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
    // The due change keeps its restriction.
    let carried = handed_over(&sessions, issued, 42, Restriction::MustChangePassword).await;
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

/// The tokens of `issued`, which hands over account `id` with `restriction` (#821), the one its
/// access token's live session reads too.
async fn handed_over(
    sessions: &Sessions,
    issued: IssuedSession,
    id: i64,
    restriction: Restriction,
) -> AuthTokenPair {
    assert_eq!(issued.account().get(), id);
    assert_eq!(issued.restriction(), restriction);
    let tokens = issued.into_tokens();
    assert_eq!(
        restriction_of(sessions, &tokens.access_token).await,
        Some(restriction)
    );
    tokens
}
