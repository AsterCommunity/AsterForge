//! Unlinking a linked identity through the flow (`ExternalFlows::unlink_in`): the identity is
//! deleted and its removal audited with the identity's details (the link side's audit names it
//! too); another account's identity, an unknown id and a repeat write nothing, and no mail goes
//! out.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_api::PageLimit;

use crate::external::sign_in::{ExternalFlowError, LinkCompletion};
use crate::external::store::{ExternalIdentity, IdentityId, Unlink};
use crate::sessions::{Recency, SessionLock, SessionProof};

use super::link::session_of;
use super::mail_step::mails;
use super::*;

/// The identity linked through `subject` to `email`'s new account (a first callback that creates
/// the account).
async fn linked_identity(world: &World, subject: &str, email: &str) -> (Account, ExternalIdentity) {
    let _signed = finish(world, &profile(subject, Some(email), Verified)).await;
    let account = account_by(world, email).await;
    let identity = world
        .flows
        .stores
        .identities
        .list_for_account(account.id(), PageLimit::new(10, u64::MAX), None)
        .await
        .expect("list")
        .items
        .into_iter()
        .find(|identity| identity.subject.as_str() == subject)
        .expect("the linked identity");
    (account, identity)
}

/// Unlinks `identity` under the session `by` locks, as a product's route does (`Any` recency).
async fn unlink_by(world: &World, by: &SessionProof, identity: IdentityId) -> Unlink {
    with_transaction(
        &AuthConnection::new(&world.db),
        async |auth| -> Result<Unlink, ExternalFlowError<Failed>> {
            let SessionLock::Held(held) =
                world.accounts.lock_session(auth, by, Recency::Any).await?
            else {
                panic!("the session is live");
            };
            world
                .flows
                .unlink_in(held.into_held(), identity, &"unlink")
                .await
        },
    )
    .await
    .expect("transaction")
}

/// The audit rows, oldest first: action, user and the details JSON.
async fn audits(world: &World) -> Vec<(String, i64, Option<String>)> {
    world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT action, user_id, details FROM aster_forge_audit_logs ORDER BY id",
        ))
        .await
        .expect("audit rows")
        .into_iter()
        .map(|row| {
            (
                row.try_get_by_index::<String>(0).expect("action"),
                row.try_get_by_index::<i64>(1).expect("user"),
                row.try_get_by_index::<Option<String>>(2).expect("details"),
            )
        })
        .collect()
}

/// The identity details a product's `flow_audit` composed, as the test product writes them.
fn identity_details(details: Option<&str>) -> serde_json::Value {
    serde_json::from_str(details.expect("details")).expect("json")
}

/// The identity's details as an audit names them: its provider, namespace and subject.
fn identity_json(identity: &ExternalIdentity) -> serde_json::Value {
    serde_json::json!({
        "provider": identity.provider.get(),
        "namespace": identity.namespace.as_str(),
        "subject": identity.subject.as_str(),
    })
}

/// Its owner unlinks a linked identity: the row is gone, one `identity_unlinked` audit names the
/// identity, nothing is mailed.
pub(super) async fn an_unlink_deletes_and_audits_the_identity(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let (owner, identity) = linked_identity(&world, "u1", "carol@mail.example").await;
    let by = session_of(&world, &owner, 0).await;
    let before = audits(&world).await;
    let mails_before = mails(&world).len();
    assert_eq!(unlink_by(&world, &by, identity.id).await, Unlink::Unlinked);
    assert_eq!(links_of(&world, "u1").await, 0, "the identity row is gone");
    assert_eq!(
        world
            .flows
            .stores
            .identities
            .find_for_account(owner.id(), identity.id)
            .await
            .expect("find"),
        None
    );
    let after = audits(&world).await;
    assert_eq!(after.len(), before.len() + 1, "one audit entry");
    let (action, user, details) = after.last().expect("the audit row");
    assert_eq!(action, "identity_unlinked");
    assert_eq!(*user, owner.id().get());
    assert_eq!(
        identity_details(details.as_deref()),
        identity_json(&identity),
        "the audit names the identity"
    );
    assert_eq!(mails(&world).len(), mails_before, "no mail");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Another account's identity, an unknown id and a repeat unlink write nothing: no delete, no
/// audit.
pub(super) async fn an_unlink_of_something_not_linked_writes_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let (owner, identity) = linked_identity(&world, "u1", "carol@mail.example").await;
    let other = account_by(&world, "user4@example.com").await;
    let before = audits(&world).await;
    let by_other = session_of(&world, &other, 0).await;
    assert_eq!(
        unlink_by(&world, &by_other, identity.id).await,
        Unlink::NotLinked,
        "another account's identity is left alone"
    );
    assert_eq!(links_of(&world, "u1").await, 1);
    assert_eq!(audits(&world).await.len(), before.len(), "nothing audited");
    let by_owner = session_of(&world, &owner, 0).await;
    assert_eq!(
        unlink_by(&world, &by_owner, IdentityId::new(1_000_000)).await,
        Unlink::NotLinked,
        "an unknown id writes nothing"
    );
    assert_eq!(audits(&world).await.len(), before.len(), "nothing audited");
    assert_eq!(
        unlink_by(&world, &by_owner, identity.id).await,
        Unlink::Unlinked
    );
    assert_eq!(audits(&world).await.len(), before.len() + 1);
    assert_eq!(
        unlink_by(&world, &by_owner, identity.id).await,
        Unlink::NotLinked,
        "already unlinked"
    );
    assert_eq!(
        audits(&world).await.len(),
        before.len() + 1,
        "no second audit"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Linking an identity audits it with the identity's details too, as the unlink does.
pub(super) async fn a_link_audit_names_the_identity(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let owner = account_by(&world, "user4@example.com").await;
    let link = super::link::to_link(&world, "k2", "user4@example.com").await;
    let by = session_of(&world, &owner, 0).await;
    assert_eq!(
        super::link::complete(&world, &by, &link).await,
        LinkCompletion::Linked
    );
    let identity = world
        .flows
        .stores
        .identities
        .list_for_account(owner.id(), PageLimit::new(10, u64::MAX), None)
        .await
        .expect("list")
        .items
        .into_iter()
        .next()
        .expect("the linked identity");
    let after = audits(&world).await;
    let (_, user, details) = after
        .iter()
        .find(|(action, ..)| action == "identity_linked")
        .expect("the link's audit");
    assert_eq!(*user, owner.id().get());
    assert_eq!(
        identity_details(details.as_deref()),
        identity_json(&identity),
        "the audit names the identity"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
