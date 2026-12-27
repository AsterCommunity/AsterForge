//! Invitations racing on `PostgreSQL` and `MySQL`: each waits for another transaction's lock and
//! decides by what that transaction committed.

use super::*;

/// An invitation revoked while an acceptance waits for its row (`PostgreSQL`, `MySQL`): the
/// acceptance read it pending, created the account and waits for the invitation's lock; once
/// the revocation commits it finds the invitation revoked and rolls back, account included.
pub(super) async fn a_revocation_meanwhile_rolls_the_acceptance_back(backend: Backend) {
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
        flow_stores(&ready, &acceptor_db, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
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
        .expect("hash");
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

/// The acceptor's flows on a connection of their own, on the world's clock.
async fn acceptor_on(world: &World, db: &DatabaseConnection) -> AccountFlows<Hooks> {
    let ready = ready_on(db, &world.clock).await;
    AccountFlows::new(
        flow_stores(&ready, db, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
    )
    .0
}

/// Two acceptances of one link at once (`PostgreSQL`, `MySQL`): the second waits for the first's
/// account on the address's key and, once the first commits, finds the address taken; one account.
pub(super) async fn two_acceptances_of_one_link_create_one_account(backend: Backend) {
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
pub(super) async fn an_invitation_expiring_while_awaited_is_not_accepted(backend: Backend) {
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
        .expect("hash");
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

/// Two issues to one address at once (`PostgreSQL`, `MySQL`): the second's hook reads before
/// the first commits, then it waits for the first's allowance slot; once the first commits, the minute's slot is taken: `AllowanceUsedUp`, one
/// invitation, one mail.
pub(super) async fn an_issue_waiting_for_another_finds_the_minute_taken(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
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
    let email = NormalizedEmail::parse("wes@example.com").expect("address");
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let holding = tokio::spawn({
        let (reached, release, email) = (reached.clone(), release.clone(), email.clone());
        let wakeup = world.mail_wakeup.clone();
        async move {
            with_transaction_effects(
                &AuthConnection::new(&first_db),
                MailOutboxWake::new(wakeup),
                async |auth, wake| {
                    let issued = first
                        .issue_invitation_in(
                            auth,
                            &Actor::Offline,
                            &email,
                            &REQUEST,
                            &"invite",
                            wake,
                        )
                        .await?;
                    reached.notify_one();
                    release.notified().await;
                    Ok::<_, FlowError<HookFailed>>(matches!(issued, InvitationIssue::Issued(_)))
                },
            )
            .await
        }
    });
    reached.notified().await;
    world.hooks.0.admin_reads.store(true, Ordering::SeqCst);
    let second_wakeup = world.mail_wakeup.clone();
    let mut waiting = tokio::spawn(async move {
        with_transaction_effects(
            &AuthConnection::new(&second_db),
            MailOutboxWake::new(second_wakeup),
            async |auth, wake| {
                second
                    .issue_invitation_in(auth, &Actor::Offline, &email, &REQUEST, &"invite", wake)
                    .await
            },
        )
        .await
    });
    wait_for_lock_waiter(&world.db, &[session], &mut waiting, "the second waits").await;
    release.notify_one();
    assert!(holding.await.expect("first").expect("first issued"));
    let second = waiting.await.expect("second").expect("answered");
    assert!(
        matches!(second, InvitationIssue::AllowanceUsedUp { .. }),
        "{second:?}"
    );
    assert_eq!(count(&world, "aster_forge_auth_invitations").await, 1);
    assert_eq!(invitation_mails(&world).await.len(), 1);
    world.db.close().await.expect("close");
    database.cleanup().await;
}
