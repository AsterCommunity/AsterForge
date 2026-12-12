//! Invitations (#683): issued and mailed by Forge, revoked, superseded, previewed and accepted;
//! accepting one creates the account with its address proven.

#![expect(
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::lifecycle::invitation::State as InvitationState;
use aster_forge_auth::accounts::{Invitation, InvitationId};
use aster_forge_auth::flows::{FlowError, InvitationAcceptance, InvitationIssue, InvitationRevoke};
use aster_forge_auth::sessions::Actor;

use super::registration::{PASSWORD, find};
use super::*;

/// The invitations' lifetime here: the policy's default, seven days.
const LIFETIME: i64 = 604_800;

/// What an acceptance did, outside its transaction.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Accepted {
    Account(AccountId),
    UsernameTaken,
    EmailTaken,
    NotValid,
}

/// Issues an invitation to `email` in a transaction of its own, the server's command line acting.
async fn issue(
    world: &World,
    flows: &AccountFlows<Hooks>,
    email: &str,
) -> Result<InvitationIssue, FlowError<HookFailed>> {
    let email = NormalizedEmail::parse(email).expect("address");
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        flows
            .issue_invitation_in(auth, &Actor::Offline, &email, &"invite")
            .await
    })
    .await
}

/// The issued invitation, or a panic naming what happened instead.
async fn issued(world: &World, flows: &AccountFlows<Hooks>, email: &str) -> Invitation {
    match issue(world, flows, email).await.expect("issued") {
        InvitationIssue::Issued(invitation) => invitation,
        other => panic!("{email}: not issued: {other:?}"),
    }
}

/// Finds the invitation of `token` and accepts it as `name` in a transaction of its own; the
/// product writes nothing else.
async fn accept(
    world: &World,
    flows: &AccountFlows<Hooks>,
    token: &str,
    name: &str,
) -> Result<Accepted, FlowError<HookFailed>> {
    let username = UsernamePolicy::ASCII_4_TO_16.parse(name).expect("username");
    let hash = world
        .credentials
        .hash_new_password(PASSWORD)
        .await
        .expect("hash")
        .expect("within the limit");
    let Some(found) = flows.find_invitation(token).await? else {
        return Ok(Accepted::NotValid);
    };
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok(
            match flows
                .accept_invitation_in(auth, found, &username, &hash, &"accept")
                .await?
            {
                InvitationAcceptance::Accepted(created) => {
                    Accepted::Account(created.account().id())
                }
                InvitationAcceptance::UsernameTaken => Accepted::UsernameTaken,
                InvitationAcceptance::EmailTaken => Accepted::EmailTaken,
            },
        )
    })
    .await
}

/// Revokes `id` in a transaction of its own.
async fn revoke(world: &World, flows: &AccountFlows<Hooks>, id: InvitationId) -> InvitationRevoke {
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        flows.revoke_invitation_in(auth, &Actor::Offline, id).await
    })
    .await
    .expect("revoke")
}

/// The invitation mails in the outbox, oldest first: (to, link, superseded).
async fn invitation_mails(world: &World) -> Vec<(String, String, bool)> {
    world
        .db
        .query_all_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT to_address, payload_json, status FROM aster_forge_mail_outbox \
             WHERE template_code = 'invitation' ORDER BY id",
        ))
        .await
        .expect("outbox rows")
        .into_iter()
        .map(|row| {
            let text = |index| row.try_get_by_index::<String>(index).expect("text");
            let payload: serde_json::Value = serde_json::from_str(&text(1)).expect("payload");
            (
                text(0),
                payload["link"].as_str().unwrap_or_default().to_owned(),
                text(2) == "superseded",
            )
        })
        .collect()
}

/// The link of the last invitation mail.
async fn last_link(world: &World) -> String {
    invitation_mails(world)
        .await
        .pop()
        .expect("an invitation mail")
        .1
}

/// The link token of invitation `id`: `None` when there is none, else whether it was consumed.
async fn link_token(world: &World, id: InvitationId) -> Option<bool> {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!(
                "SELECT consumed_at FROM aster_forge_auth_verification_tokens \
                 WHERE subject = 'com.astercosm.forge.auth.invitation#{id}'"
            ),
        ))
        .await
        .expect("token row")
        .map(|row| {
            row.try_get_by_index::<Option<DateTime<Utc>>>(0)
                .expect("consumed_at")
                .is_some()
        })
}

/// Every invitation, newest first.
async fn listed(world: &World) -> Vec<Invitation> {
    world
        .accounts
        .invitation_page(100, None)
        .await
        .expect("page")
        .items
}

/// How many rows `table` has.
async fn count(world: &World, table: &str) -> i64 {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!("SELECT COUNT(*) FROM {table}"),
        ))
        .await
        .expect("count")
        .expect("a row")
        .try_get_by_index::<i64>(0)
        .expect("count")
}

/// An issue mails the link to the address and nowhere else (the answer carries none); the
/// preview shows the address; accepting creates an active account with the address proven,
/// ends the invitation (keeping the account, not the address), spends the link and audits the
/// acceptance.
async fn an_accepted_invitation_proves_the_address(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let invitation = issued(&world, &flows, "Ivy@Example.com").await;
    assert_eq!(invitation.state(), InvitationState::Pending);
    assert_eq!(invitation.email(), Some("ivy@example.com"));
    assert_eq!(invitation.issued_by(), None, "the command line");
    assert_eq!(invitation.issued_at(), at(T0));
    assert_eq!(
        invitation.expires_at(),
        at(T0 + LIFETIME),
        "the lifetime from the issue"
    );
    let mails = invitation_mails(&world).await;
    assert_eq!(mails.len(), 1);
    assert_eq!(mails[0].0, "ivy@example.com", "to the invited address");
    let link = mails[0].1.clone();
    assert!(!link.is_empty(), "the mail carries the link");
    assert!(
        !format!("{invitation:?}").contains("ivy"),
        "Debug hides the address"
    );

    let preview = flows
        .find_invitation(&link)
        .await
        .expect("find")
        .expect("valid");
    assert_eq!(preview.email(), "ivy@example.com");
    assert_eq!(preview.expires_at(), at(T0 + LIFETIME));

    world.clock.advance(chrono::TimeDelta::seconds(30));
    let Accepted::Account(id) = accept(&world, &flows, &link, "ivy_new")
        .await
        .expect("accepted")
    else {
        panic!("accepted");
    };
    let account = find(&world, "ivy_new").await.expect("the account");
    assert_eq!(account.id(), id);
    assert_eq!(account.email(), "ivy@example.com");
    assert_eq!(account.status(), AccountStatus::Active);
    assert_eq!(
        account.standing(),
        aster_forge_auth::accounts::EmailStanding::Proven { at: at(T0 + 30) },
        "proven when the account was created"
    );
    assert!(account.has_password());
    assert!(!account.must_change_password());
    let [accepted] = listed(&world).await.try_into().expect("one invitation");
    assert_eq!(accepted.state(), InvitationState::Accepted);
    assert_eq!(accepted.accepted_account(), Some(id));
    assert_eq!(accepted.email(), None, "the account has the address now");
    assert_eq!(accepted.ended_at(), Some(at(T0 + 30)));
    assert_eq!(
        world.audits().await,
        [(
            AccountEvent::CreatedThroughInvitation,
            id,
            "accept".to_owned()
        )]
    );
    assert_eq!(
        link_token(&world, accepted.id()).await,
        Some(true),
        "the link is consumed"
    );
    assert_eq!(
        accept(&world, &flows, &link, "ivy_other")
            .await
            .expect("refused"),
        Accepted::NotValid,
        "the link is spent"
    );
    assert!(flows.find_invitation(&link).await.expect("find").is_none());
    assert!(find(&world, "ivy_other").await.is_none());
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A new invitation to an address revokes the pending one with its link and the unsent mail;
/// an administrator's revocation ends one; a revoked or unknown one is reported, not written.
async fn a_new_invitation_supersedes_and_a_revocation_ends(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let first = issued(&world, &flows, "jo@example.com").await;
    let first_link = last_link(&world).await;
    world.clock.advance(chrono::TimeDelta::seconds(61));
    let second = issued(&world, &flows, "jo@example.com").await;
    let second_link = last_link(&world).await;
    assert_ne!(first.id(), second.id());
    assert_eq!(
        link_token(&world, first.id()).await,
        None,
        "the first link is revoked"
    );
    assert_eq!(link_token(&world, second.id()).await, Some(false));
    let mails = invitation_mails(&world).await;
    assert_eq!(
        mails.iter().map(|mail| mail.2).collect::<Vec<_>>(),
        [true, false],
        "the unsent first mail is superseded"
    );
    let listed = listed(&world).await;
    assert_eq!(
        listed
            .iter()
            .map(|invitation| (invitation.id(), invitation.state()))
            .collect::<Vec<_>>(),
        [
            (second.id(), InvitationState::Pending),
            (first.id(), InvitationState::Revoked),
        ],
        "newest first"
    );
    assert_eq!(
        listed[1].email(),
        Some("jo@example.com"),
        "a revoked one keeps its address"
    );
    assert_eq!(
        accept(&world, &flows, &first_link, "jo_first")
            .await
            .expect("refused"),
        Accepted::NotValid,
        "the superseded link is dead"
    );

    let InvitationRevoke::Revoked(revoked) = revoke(&world, &flows, second.id()).await else {
        panic!("revoked");
    };
    assert_eq!(revoked.state(), InvitationState::Revoked);
    assert_eq!(revoked.ended_at(), Some(at(T0 + 61)));
    assert_eq!(
        link_token(&world, second.id()).await,
        None,
        "its link is revoked"
    );
    assert_eq!(
        accept(&world, &flows, &second_link, "jo_second")
            .await
            .expect("refused"),
        Accepted::NotValid,
        "the revoked link is dead"
    );
    let InvitationRevoke::NotPending(again) = revoke(&world, &flows, second.id()).await else {
        panic!("not pending");
    };
    assert_eq!(again.state(), InvitationState::Revoked, "it says why");
    assert!(matches!(
        revoke(&world, &flows, InvitationId::new(12_345)).await,
        InvitationRevoke::NotFound
    ));
    assert_eq!(count(&world, ACCOUNTS_TABLE).await, 0, "no account");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An address a live account has is not invited, and nothing is written; an expired invitation
/// is shown so and refused; the allowance of one a minute holds per address.
async fn taken_expired_and_allowance(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    seed(&world.db, 1, "assumed", "active").await;
    assert!(matches!(
        issue(&world, &flows, "user1@example.com")
            .await
            .expect("answered"),
        InvitationIssue::EmailTaken
    ));
    assert!(listed(&world).await.is_empty(), "no invitation");
    assert!(invitation_mails(&world).await.is_empty(), "no mail");
    assert!(
        matches!(
            issue(&world, &flows, "user1@example.com")
                .await
                .expect("answered"),
            InvitationIssue::AllowanceUsedUp { .. }
        ),
        "the refused issue counted against the address's allowance"
    );

    let expiring = issued(&world, &flows, "kim@example.com").await;
    let link = last_link(&world).await;
    match issue(&world, &flows, "kim@example.com")
        .await
        .expect("answered")
    {
        InvitationIssue::AllowanceUsedUp { retry_after } => {
            assert_eq!(retry_after, std::time::Duration::from_mins(1));
        }
        other => panic!("one a minute: {other:?}"),
    }
    assert_eq!(
        listed(&world).await.len(),
        1,
        "the refused issue wrote nothing"
    );
    world.clock.advance(chrono::TimeDelta::seconds(LIFETIME));
    assert!(flows.find_invitation(&link).await.expect("find").is_none());
    assert_eq!(
        accept(&world, &flows, &link, "kim_new")
            .await
            .expect("refused"),
        Accepted::NotValid
    );
    let [expired] = listed(&world).await.try_into().expect("one");
    assert_eq!(
        expired.state(),
        InvitationState::Expired,
        "judged at the read"
    );
    let InvitationRevoke::NotPending(not_revoked) = revoke(&world, &flows, expiring.id()).await
    else {
        panic!("an expired invitation is not revoked");
    };
    assert_eq!(not_revoked.state(), InvitationState::Expired);
    // An expired one stays as it is when the address is invited again.
    let again = issued(&world, &flows, "kim@example.com").await;
    let states: Vec<_> = listed(&world)
        .await
        .iter()
        .map(|invitation| (invitation.id(), invitation.state()))
        .collect();
    assert_eq!(
        states,
        [
            (again.id(), InvitationState::Pending),
            (expiring.id(), InvitationState::Expired),
        ]
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A taken name or an address taken since the issue leaves the invitation pending, its link
/// live: the invitee chooses another name.
async fn a_taken_name_keeps_the_invitation(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    seed(&world.db, 1, "assumed", "active").await;
    issued(&world, &flows, "lee@example.com").await;
    let link = last_link(&world).await;
    assert_eq!(
        accept(&world, &flows, &link, "user1")
            .await
            .expect("answered"),
        Accepted::UsernameTaken
    );
    let [pending] = listed(&world).await.try_into().expect("one");
    assert_eq!(pending.state(), InvitationState::Pending);
    assert!(matches!(
        accept(&world, &flows, &link, "lee_new")
            .await
            .expect("accepted"),
        Accepted::Account(_)
    ));

    issued(&world, &flows, "max@example.com").await;
    let link = last_link(&world).await;
    // An id far above the sequence's: the acceptance above took the next one.
    seed(&world.db, 50, "assumed", "active").await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET email = 'max@example.com' WHERE id = 50"
        ))
        .await
        .expect("the address taken since");
    assert_eq!(
        accept(&world, &flows, &link, "max_new")
            .await
            .expect("answered"),
        Accepted::EmailTaken
    );
    assert!(find(&world, "max_new").await.is_none());
    assert!(flows.find_invitation(&link).await.expect("find").is_some());
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// With password sign-in off nothing is issued or accepted (an invitee sets a password); a
/// malformed token is not valid.
async fn password_sign_in_off_refuses_invitations(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    issued(&world, &flows, "nia@example.com").await;
    let link = last_link(&world).await;
    assert_eq!(
        accept(&world, &flows, "not a token", "nia_new")
            .await
            .expect("answered"),
        Accepted::NotValid
    );
    let (off, _worker) = world.flows_with(policy(PasswordSignIn::Disabled));
    assert!(matches!(
        issue(&world, &off, "oda@example.com").await,
        Err(FlowError::Disabled)
    ));
    assert!(matches!(
        accept(&world, &off, &link, "nia_new").await,
        Err(FlowError::Disabled)
    ));
    assert_eq!(listed(&world).await.len(), 1);
    assert_eq!(count(&world, ACCOUNTS_TABLE).await, 0);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The list pages newest first by its cursor and counts every invitation.
async fn the_list_pages_newest_first(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let mut ids = Vec::new();
    for index in 0..3 {
        ids.push(
            issued(&world, &flows, &format!("p{index}@example.com"))
                .await
                .id(),
        );
    }
    ids.reverse();
    let first = world.accounts.invitation_page(2, None).await.expect("page");
    assert_eq!(first.total, 3);
    assert_eq!(
        first.items.iter().map(Invitation::id).collect::<Vec<_>>(),
        ids[..2]
    );
    let second = world
        .accounts
        .invitation_page(2, first.next_cursor.as_ref())
        .await
        .expect("page");
    assert_eq!(
        second.items.iter().map(Invitation::id).collect::<Vec<_>>(),
        ids[2..]
    );
    assert!(second.next_cursor.is_none());
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An invitation revoked while an acceptance waits for its row (`PostgreSQL`, `MySQL`): the
/// acceptance read it pending, created the account and waits for the invitation's lock; once
/// the revocation commits it finds the invitation revoked and rolls back, account included.
#[cfg(feature = "database-container-tests")]
async fn a_revocation_meanwhile_rolls_the_acceptance_back(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let invitation = issued(&world, &flows, "pia@example.com").await;
    let link = last_link(&world).await;
    let mut connections = independent_connections(&database, 2).await;
    let acceptor_db = connections.pop().expect("acceptor");
    let holder = connections.pop().expect("holder");
    let ready = ready_on(&acceptor_db, &world.clock).await;
    let (acceptor, _acceptor_worker) = AccountFlows::new(
        flow_stores(&ready, &acceptor_db),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
    );
    let session = Session::of(&acceptor_db)
        .await
        .unwrap()
        .expect("not SQLite");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_invitations SET status = 'revoked' WHERE id = {}",
            invitation.id()
        ))
        .await
        .expect("revoke meanwhile");
    let hash = world
        .credentials
        .hash_new_password(PASSWORD)
        .await
        .expect("hash")
        .expect("within the limit");
    let username = UsernamePolicy::ASCII_4_TO_16
        .parse("pia_new")
        .expect("username");
    let found = acceptor
        .find_invitation(&link)
        .await
        .expect("find")
        .expect("pending before the revocation commits");
    let mut task = tokio::spawn(async move {
        with_transaction(&AuthConnection::new(&acceptor_db), async |auth| {
            acceptor
                .accept_invitation_in(auth, found, &username, &hash, &"accept")
                .await
                .map(|accepted| matches!(accepted, InvitationAcceptance::Accepted(_)))
        })
        .await
    });
    wait_for_lock_waiter(&world.db, &[session], &mut task, "the acceptance waits").await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit the revocation");
    let outcome = task.await.expect("the acceptance's task");
    assert!(
        matches!(outcome, Err(FlowError::InvitationEndedMeanwhile)),
        "{outcome:?}"
    );
    assert!(find(&world, "pia_new").await.is_none(), "rolled back");
    assert_eq!(count(&world, ACCOUNTS_TABLE).await, 0);
    holder.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The invitations (#683): their own tests beside the flows' contracts, so each runs in its own
/// test thread's stack.
async fn contract(backend: Backend) {
    Box::pin(an_accepted_invitation_proves_the_address(backend)).await;
    Box::pin(a_new_invitation_supersedes_and_a_revocation_ends(backend)).await;
    Box::pin(taken_expired_and_allowance(backend)).await;
    Box::pin(a_taken_name_keeps_the_invitation(backend)).await;
    Box::pin(password_sign_in_off_refuses_invitations(backend)).await;
    Box::pin(the_list_pages_newest_first(backend)).await;
    Box::pin(an_address_of_any_live_account_is_taken(backend)).await;
    Box::pin(five_invitations_a_day(backend)).await;
    Box::pin(the_product_decides_who_may_invite(backend)).await;
}

/// `issue_invitation_in`: 6840 bytes reached on 1.95.0 (it nests in a product's handler, as
/// `create_account_in` does: 7704); its mail is boxed inside, its refusal's audit is not (as
/// `create_account_in`'s isn't).
const ISSUE: usize = 6900;
/// `accept_invitation_in`: 7632 bytes reached on 1.95.0.
const ACCEPT: usize = 7700;

/// The futures a product's handler nests fit the stack budget (see `stack.rs`).
async fn the_invitation_futures_fit_the_stack_budget() {
    let (database, db) = Backend::Sqlite.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let email = NormalizedEmail::parse("sam@example.com").expect("address");
    let issue = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let issue = flows.issue_invitation_in(auth, &Actor::Offline, &email, &"invite");
        let size = std::mem::size_of_val(&issue);
        let InvitationIssue::Issued(_) = issue.await? else {
            panic!("issued");
        };
        Ok::<_, FlowError<HookFailed>>(size)
    })
    .await
    .expect("issued");
    let found = flows
        .find_invitation(&last_link(&world).await)
        .await
        .expect("find")
        .expect("pending");
    let username = UsernamePolicy::ASCII_4_TO_16
        .parse("sam_new")
        .expect("username");
    let hash = world
        .credentials
        .hash_new_password(PASSWORD)
        .await
        .expect("hash")
        .expect("within the limit");
    let accept = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let accept = flows.accept_invitation_in(auth, found, &username, &hash, &"accept");
        let size = std::mem::size_of_val(&accept);
        let InvitationAcceptance::Accepted(_) = accept.await? else {
            panic!("accepted");
        };
        Ok::<_, FlowError<HookFailed>>(size)
    })
    .await
    .expect("accepted");
    assert!(
        issue <= ISSUE && accept <= ACCEPT,
        "issue_invitation_in {issue} bytes (budget {ISSUE}), accept_invitation_in {accept} \
         ({ACCEPT})"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_invitations() {
    Box::pin(contract(Backend::Sqlite)).await;
    Box::pin(the_invitation_futures_fit_the_stack_budget()).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_invitations() {
    Box::pin(contract(Backend::Postgres)).await;
    Box::pin(a_revocation_meanwhile_rolls_the_acceptance_back(
        Backend::Postgres,
    ))
    .await;
    Box::pin(two_acceptances_of_one_link_create_one_account(
        Backend::Postgres,
    ))
    .await;
    Box::pin(an_invitation_expiring_while_awaited_is_not_accepted(
        Backend::Postgres,
    ))
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_invitations() {
    Box::pin(contract(Backend::MySql)).await;
    Box::pin(a_revocation_meanwhile_rolls_the_acceptance_back(
        Backend::MySql,
    ))
    .await;
    Box::pin(two_acceptances_of_one_link_create_one_account(
        Backend::MySql,
    ))
    .await;
    Box::pin(an_invitation_expiring_while_awaited_is_not_accepted(
        Backend::MySql,
    ))
    .await;
}

/// An address held by any live account is not invited (47, #747): a disabled one, and one awaiting
/// activation inside its registration window (its acceptance would find the address taken).
async fn an_address_of_any_live_account_is_taken(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    seed(&world.db, 1, "assumed", "disabled").await;
    seed(&world.db, 2, "awaiting_activation", "active").await;
    for email in ["user1@example.com", "user2@example.com"] {
        assert!(
            matches!(
                issue(&world, &flows, email).await.expect("answered"),
                InvitationIssue::EmailTaken
            ),
            "{email} is taken"
        );
    }
    assert!(invitation_mails(&world).await.is_empty(), "nothing mailed");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The address's allowance: five invitations a day, one a minute apart; the sixth waits for the
/// day, whoever issues it.
async fn five_invitations_a_day(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    for _ in 0..5 {
        issued(&world, &flows, "uma@example.com").await;
        world.clock.advance(chrono::TimeDelta::seconds(61));
    }
    assert!(
        matches!(
            issue(&world, &flows, "uma@example.com")
                .await
                .expect("answered"),
            InvitationIssue::AllowanceUsedUp { .. }
        ),
        "the sixth in a day"
    );
    assert_eq!(invitation_mails(&world).await.len(), 5);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The product's `may_administer_in` decides who may invite (`AdminRequest::Invite`): a refusal
/// is audited with the address it named, and writes nothing else: no invitation, no mail, and no
/// allowance slot, so the address can be invited right after it.
async fn the_product_decides_who_may_invite(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    world.hooks.0.refuse_admin.store(true, Ordering::SeqCst);
    let refused = issue(&world, &flows, "ora@example.com")
        .await
        .expect("answered");
    assert!(matches!(refused, InvitationIssue::Refused), "{refused:?}");
    assert_eq!(
        *world.hooks.0.admin_asked.lock().expect("asked"),
        [(AdminActor::Offline, AdminAction::Invite)]
    );
    let audits: Vec<_> = world
        .audits()
        .await
        .into_iter()
        .map(|(event, user, _)| (event, user.get()))
        .collect();
    assert_eq!(
        audits,
        [(AccountEvent::AdministrationRefused(AdminAction::Invite), 0)]
    );
    let named = world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            "SELECT entity_name FROM aster_forge_audit_logs",
        ))
        .await
        .expect("query")
        .expect("a row")
        .try_get_by_index::<Option<String>>(0)
        .expect("entity name");
    assert_eq!(named.as_deref(), Some("ora@example.com"));
    assert_eq!(count(&world, "aster_forge_auth_invitations").await, 0);
    assert_eq!(invitation_mails(&world).await, []);
    world.hooks.0.refuse_admin.store(false, Ordering::SeqCst);
    issued(&world, &flows, "ora@example.com").await;
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The acceptor's flows on a connection of their own, on the world's clock.
#[cfg(feature = "database-container-tests")]
async fn acceptor_on(world: &World, db: &DatabaseConnection) -> AccountFlows<Hooks> {
    let ready = ready_on(db, &world.clock).await;
    AccountFlows::new(
        flow_stores(&ready, db),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
    )
    .0
}

/// Two acceptances of one link at once (`PostgreSQL`, `MySQL`): the second waits for the first's
/// account on the address's key and, once the first commits, finds the address taken; one account.
#[cfg(feature = "database-container-tests")]
async fn two_acceptances_of_one_link_create_one_account(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    issued(&world, &flows, "vic@example.com").await;
    let link = last_link(&world).await;
    let mut connections = independent_connections(&database, 2).await;
    let (first_db, second_db) = (
        connections.pop().expect("first"),
        connections.pop().expect("second"),
    );
    let (first, second) = (
        acceptor_on(&world, &first_db).await,
        acceptor_on(&world, &second_db).await,
    );
    let session = Session::of(&second_db).await.unwrap().expect("not SQLite");
    let new_hash = async || {
        world
            .credentials
            .hash_new_password(PASSWORD)
            .await
            .expect("hash")
            .expect("within the limit")
    };
    let (hash, second_hash) = (new_hash().await, new_hash().await);
    let found = |flows: &AccountFlows<Hooks>| {
        let (flows, link) = (flows.clone(), link.clone());
        async move {
            flows
                .find_invitation(&link)
                .await
                .expect("find")
                .expect("pending")
        }
    };
    let (found_first, found_second) = (found(&first).await, found(&second).await);
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let holding = tokio::spawn({
        let (reached, release) = (reached.clone(), release.clone());
        async move {
            let username = UsernamePolicy::ASCII_4_TO_16
                .parse("vic_one")
                .expect("name");
            with_transaction(&AuthConnection::new(&first_db), async |auth| {
                let accepted = first
                    .accept_invitation_in(auth, found_first, &username, &hash, &"accept")
                    .await?;
                reached.notify_one();
                release.notified().await;
                Ok::<_, FlowError<HookFailed>>(matches!(
                    accepted,
                    InvitationAcceptance::Accepted(_)
                ))
            })
            .await
        }
    });
    reached.notified().await;
    let mut waiting = tokio::spawn(async move {
        let username = UsernamePolicy::ASCII_4_TO_16
            .parse("vic_two")
            .expect("name");
        with_transaction(&AuthConnection::new(&second_db), async |auth| {
            Ok::<_, FlowError<HookFailed>>(
                match second
                    .accept_invitation_in(auth, found_second, &username, &second_hash, &"accept")
                    .await?
                {
                    InvitationAcceptance::EmailTaken => "email_taken",
                    InvitationAcceptance::UsernameTaken => "username_taken",
                    InvitationAcceptance::Accepted(_) => "accepted",
                },
            )
        })
        .await
    });
    wait_for_lock_waiter(&world.db, &[session], &mut waiting, "the second waits").await;
    release.notify_one();
    assert!(holding.await.expect("first").expect("first accepted"));
    assert_eq!(
        waiting.await.expect("second").expect("answered"),
        "email_taken"
    );
    assert!(find(&world, "vic_one").await.is_some());
    assert!(find(&world, "vic_two").await.is_none());
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An invitation that expires while its acceptance waits for its row (`PostgreSQL`, `MySQL`): the
/// acceptance judges it by the clock read after the lock, so it ended meanwhile, account rolled
/// back. A reading before the lock would have taken it as pending.
#[cfg(feature = "database-container-tests")]
async fn an_invitation_expiring_while_awaited_is_not_accepted(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let invitation = issued(&world, &flows, "wes@example.com").await;
    let link = last_link(&world).await;
    let mut connections = independent_connections(&database, 2).await;
    let (acceptor_db, holder) = (
        connections.pop().expect("acceptor"),
        connections.pop().expect("holder"),
    );
    let acceptor = acceptor_on(&world, &acceptor_db).await;
    let session = Session::of(&acceptor_db)
        .await
        .unwrap()
        .expect("not SQLite");
    let found = acceptor
        .find_invitation(&link)
        .await
        .expect("find")
        .expect("pending");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_invitations SET status = status WHERE id = {}",
            invitation.id()
        ))
        .await
        .expect("hold the row");
    let hash = world
        .credentials
        .hash_new_password(PASSWORD)
        .await
        .expect("hash")
        .expect("within the limit");
    let mut task = tokio::spawn(async move {
        let username = UsernamePolicy::ASCII_4_TO_16
            .parse("wes_new")
            .expect("name");
        with_transaction(&AuthConnection::new(&acceptor_db), async |auth| {
            acceptor
                .accept_invitation_in(auth, found, &username, &hash, &"accept")
                .await
                .map(|accepted| matches!(accepted, InvitationAcceptance::Accepted(_)))
        })
        .await
    });
    wait_for_lock_waiter(&world.db, &[session], &mut task, "the acceptance waits").await;
    world.clock.advance(chrono::TimeDelta::seconds(LIFETIME));
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("release the row");
    let outcome = task.await.expect("the acceptance's task");
    assert!(
        matches!(outcome, Err(FlowError::InvitationEndedMeanwhile)),
        "{outcome:?}"
    );
    assert!(find(&world, "wes_new").await.is_none(), "rolled back");
    holder.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
