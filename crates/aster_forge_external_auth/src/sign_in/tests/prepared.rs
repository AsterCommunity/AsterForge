//! Accounts prepared in advance (K9, design §2.7): preparing, claiming, resetting the sign-in,
//! and what removes a preparation.

use aster_forge_auth::flows::{
    AdminChange, AdminOutcome, ClaimKind, FlowError, NameAfterDeletion, OtherWaysIn,
    PreparedCreated,
};
use aster_forge_auth::sessions::{Actor, AdminLock, Recency};

use super::mail_step::mails;
use super::*;
use crate::flow::{ExternalId, IdKind};
use crate::sign_in::{ClaimMethod, ExternalFlowError, SignedInHow, Unworkable};

/// The issuer of the test provider's claim ids.
const ISSUER: &str = "https://idp.example";

/// A profile of `subject` whose claim id is `subject` at the test issuer.
pub(super) fn claiming(subject: &str, email: Option<&str>, verified: bool) -> ExternalAuthProfile {
    ExternalAuthProfile {
        claim_id: Some(ExternalId {
            kind: IdKind::OidcSub,
            issuer: ISSUER.to_owned(),
            id: subject.to_owned(),
        }),
        ..profile(subject, email, verified)
    }
}

pub(super) fn by_id(id: &str) -> ClaimMethod {
    ClaimMethod::ExternalId {
        provider: PROVIDER,
        id: id.to_owned(),
    }
}

/// Prepares `name` / `email` claimed by `method`: the account, or the flows' error.
pub(super) async fn prepare(
    world: &World,
    name: &str,
    email: &str,
    method: &ClaimMethod,
) -> Result<AccountId, ExternalFlowError<Failed>> {
    let username = UsernamePolicy::ASCII_4_TO_16.parse(name).expect("name");
    let email = NormalizedEmail::parse(email).expect("email");
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        match world
            .flows
            .create_prepared_in(auth, &username, &email, method)
            .await?
        {
            PreparedCreated::Held(held) => Ok(held.account().id()),
            other => panic!("prepared, not {other:?}"),
        }
    })
    .await
}

async fn prepared_rows(world: &World) -> i64 {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT COUNT(*) FROM aster_forge_external_auth_prepared_sign_ins".to_owned(),
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("count")
}

/// Runs `change` on `target` from the command line with the external flows' steps.
async fn administer(
    world: &World,
    target: AccountId,
    change: AdminChange<'_>,
    method: Option<&ClaimMethod>,
) -> Result<AdminOutcome, FlowError<Failed>> {
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AdminLock::Held(held) = accounts
            .lock_for_admin(auth, &Actor::Offline, target, Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("live");
        };
        let flows = &world.flows;
        let done = match method {
            Some(method) => {
                flows
                    .accounts
                    .administer_in(held, &[change], &flows.steps_for(method), &"admin")
                    .await?
            }
            None => {
                flows
                    .accounts
                    .administer_in(held, &[change], &flows.steps(), &"admin")
                    .await?
            }
        };
        Ok(done.outcome())
    })
    .await
}

fn claimed(answer: &ExternalSignIn) -> bool {
    matches!(
        answer,
        ExternalSignIn::SignedIn {
            how: SignedInHow::Claimed,
            ..
        }
    )
}

/// An external id claims its account whatever the address: assumed, the identity linked, the
/// preparation gone, the notice mailed; the identity signs in through the link afterwards. An
/// authoritative address claims an account prepared for it by this provider: proven.
async fn prepared_accounts_are_claimed(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let pat = prepare(&world, "patp", "pat@mail.example", &by_id("p1"))
        .await
        .expect("prepare");
    assert_eq!(prepared_rows(&world).await, 1);
    assert!(claimed(&finish(&world, &claiming("p1", None, false)).await));
    let account = account_by(&world, "pat@mail.example").await;
    assert_eq!(account.id(), pat);
    assert_eq!(account.standing(), EmailStanding::Assumed);
    assert!(!has_password(&world, pat).await);
    assert_eq!(prepared_rows(&world).await, 0);
    let notice = mails(&world).pop().expect("a notice");
    assert_eq!(
        (notice.kind, notice.to.as_str()),
        ("account_claimed", "pat@mail.example")
    );
    assert!(matches!(
        finish(&world, &claiming("p1", None, false)).await,
        ExternalSignIn::SignedIn {
            how: SignedInHow::Linked,
            ..
        }
    ));
    let method = ClaimMethod::AuthoritativeEmail { provider: PROVIDER };
    let quinn = prepare(&world, "quinn", "quinn@corp.example", &method)
        .await
        .expect("prepare");
    assert!(
        matches!(
            finish(&world, &profile("q1", Some("quinn@corp.example"), false)).await,
            ExternalSignIn::VerificationRequired { .. }
        ),
        "not authoritative in these claims: the mail step, which never claims"
    );
    assert!(claimed(
        &finish(&world, &profile("q1", Some("quinn@corp.example"), true)).await
    ));
    let account = account_by(&world, "quinn@corp.example").await;
    assert_eq!(account.id(), quinn);
    assert!(matches!(account.standing(), EmailStanding::Proven { .. }));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A method that can't work is refused when it is chosen (m12), and nothing is written: the
/// provider off, no claim ids, no authority for the domain, an id another account is prepared
/// for or linked to.
async fn unworkable_methods_are_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let workable = async |method: &ClaimMethod, email: &str| {
        world
            .flows
            .claim_method_workable(method, &NormalizedEmail::parse(email).expect("email"))
            .await
            .expect("workable")
    };
    let refused = async |name: &str, email: &str, method: &ClaimMethod| {
        matches!(
            prepare(&world, name, email, method).await,
            Err(ExternalFlowError::Flow(FlowError::ClaimUnworkable))
        )
    };
    let authoritative = ClaimMethod::AuthoritativeEmail { provider: PROVIDER };
    assert_eq!(
        workable(&authoritative, "rae@mail.example").await,
        Err(Unworkable::NotAuthoritative)
    );
    assert!(refused("raer", "rae@mail.example", &authoritative).await);
    assert_eq!(workable(&by_id("x1"), "sam@mail.example").await, Ok(()));
    let _sam = prepare(&world, "samx", "sam@mail.example", &by_id("x1"))
        .await
        .expect("prepare");
    assert_eq!(
        workable(&by_id("x1"), "tom@mail.example").await,
        Err(Unworkable::IdPrepared)
    );
    assert!(refused("tomx", "tom@mail.example", &by_id("x1")).await);
    let _linked = finish(&world, &profile("x2", Some("uma@mail.example"), true)).await;
    assert_eq!(
        workable(&by_id("x2"), "vic@mail.example").await,
        Err(Unworkable::IdLinked)
    );
    assert!(refused("vicx", "vic@mail.example", &by_id("x2")).await);
    set_policy(&world, |policy| policy.claims = None);
    assert_eq!(
        workable(&by_id("x3"), "wes@mail.example").await,
        Err(Unworkable::CannotClaim)
    );
    assert!(refused("wesx", "wes@mail.example", &by_id("x3")).await);
    set_policy(&world, |policy| {
        policy.claims = open_policy().claims;
        policy.enabled = false;
    });
    assert_eq!(
        workable(&by_id("x3"), "wes@mail.example").await,
        Err(Unworkable::ProviderUnavailable)
    );
    assert!(refused("wesx", "wes@mail.example", &by_id("x3")).await);
    assert_eq!(prepared_rows(&world).await, 1, "only the first");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The product, the account and the provider decide a claim: refused by the product ("ask your
/// administrator", nothing written), a disabled account (unavailable), a provider whose claim ids
/// come from another issuer now (changed: rolled back).
async fn a_claim_is_judged_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let _yan = prepare(&world, "yann", "yan@mail.example", &by_id("y1"))
        .await
        .expect("prepare");
    world.product.0.refuse_claims.store(true, Ordering::SeqCst);
    assert!(matches!(
        finish(&world, &claiming("y1", None, false)).await,
        ExternalSignIn::Rejected(ExternalRejection::AskYourAdministrator)
    ));
    world.product.0.refuse_claims.store(false, Ordering::SeqCst);
    assert_eq!(prepared_rows(&world).await, 1, "nothing written");
    set_policy(&world, |policy| {
        policy.claims = Some(crate::flow::ClaimSource {
            kind: IdKind::OidcSub,
            issuer: "https://other.example".to_owned(),
        });
    });
    assert!(matches!(
        finish(&world, &claiming("y1", None, false)).await,
        ExternalSignIn::Rejected(ExternalRejection::ProviderChanged)
    ));
    assert_eq!(prepared_rows(&world).await, 1, "rolled back");
    set_policy(&world, |policy| policy.claims = open_policy().claims);
    // O68: prepared by authority under the provider's former issuer; the row edited since
    // hands nothing over.
    set_policy(&world, |policy| {
        policy.claims = Some(crate::flow::ClaimSource {
            kind: IdKind::OidcSub,
            issuer: "https://old.example".to_owned(),
        });
    });
    let _zoe = prepare(
        &world,
        "zoez",
        "zoe@corp.example",
        &ClaimMethod::AuthoritativeEmail { provider: PROVIDER },
    )
    .await
    .expect("prepare");
    set_policy(&world, |policy| policy.claims = open_policy().claims);
    assert!(matches!(
        finish(&world, &profile("zz", Some("zoe@corp.example"), true)).await,
        ExternalSignIn::Rejected(ExternalRejection::AskYourAdministrator)
    ));
    world
        .db
        .execute_sql(
            "UPDATE aster_forge_auth_accounts SET status = 'disabled' \
             WHERE email = 'yan@mail.example'",
        )
        .await
        .expect("disabled");
    assert!(matches!(
        finish(&world, &claiming("y1", None, false)).await,
        ExternalSignIn::Rejected(ExternalRejection::AccountUnavailable)
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// "Reset sign-in" removes every way in (the linked identity included) and prepares the account
/// for its method, which then claims it; a temporary password and a deletion remove the
/// preparation, so its id claims nothing after.
async fn resets_and_removals(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let _linked = finish(&world, &profile("z1", Some("zed@mail.example"), true)).await;
    let zed = account_by(&world, "zed@mail.example").await.id();
    assert_eq!(
        administer(
            &world,
            zed,
            AdminChange::ResetSignIn(ClaimKind::ExternalId),
            Some(&by_id("z2"))
        )
        .await
        .expect("reset"),
        AdminOutcome::Done
    );
    let account = account_by(&world, "zed@mail.example").await;
    assert_eq!(account.standing(), EmailStanding::AwaitingClaim);
    assert!(
        matches!(
            finish(&world, &profile("z1", Some("zed@mail.example"), true)).await,
            ExternalSignIn::Rejected(ExternalRejection::AskYourAdministrator)
        ),
        "the old identity was removed"
    );
    assert!(claimed(&finish(&world, &claiming("z2", None, false)).await));
    let amy = prepare(&world, "amyy", "amy@mail.example", &by_id("a1"))
        .await
        .expect("prepare");
    let hash = world
        .passwords
        .hash_new_password("Correct-Horse-9")
        .await
        .expect("hash")
        .expect("within the limit");
    assert_eq!(
        administer(
            &world,
            amy,
            AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep),
            None
        )
        .await
        .expect("temporary password"),
        AdminOutcome::Done
    );
    assert_eq!(
        prepared_rows(&world).await,
        0,
        "the password ends the claim"
    );
    assert!(!claimed(
        &finish(&world, &claiming("a1", None, false)).await
    ));
    let bea = prepare(&world, "beab", "bea@mail.example", &by_id("b1"))
        .await
        .expect("prepare");
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AdminLock::Held(held) = accounts
            .lock_for_admin(auth, &Actor::Offline, bea, Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("live");
        };
        world
            .flows
            .accounts
            .delete_account_in(
                held,
                NameAfterDeletion::Reserve,
                &world.flows.steps(),
                &"admin",
            )
            .await
            .map(|_| ())
    })
    .await
    .expect("delete");
    assert_eq!(
        prepared_rows(&world).await,
        0,
        "the deletion ends the claim"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

pub(super) async fn contract(backend: Backend) {
    Box::pin(prepared_accounts_are_claimed(backend)).await;
    Box::pin(unworkable_methods_are_refused(backend)).await;
    Box::pin(a_claim_is_judged_again(backend)).await;
    Box::pin(resets_and_removals(backend)).await;
}
