//! The activation itself (§3.2): the link and the password, under the account's lock.
#![expect(clippy::string_slice, reason = "test code: a panic fails the test")]

use aster_forge_auth::flows::{Activation, FlowError};

use super::registration::{NotRegistered, PASSWORD, Product, find, register_as, registered};
use super::*;

fn source() -> aster_forge_utils::net::ClientAddress {
    client("192.0.2.1")
}

/// The link of the last mail to `to`.
pub(super) async fn last_link(world: &World, to: &str) -> String {
    world
        .mails()
        .await
        .into_iter()
        .rev()
        .find(|sent| sent.to == to)
        .expect("a mail")
        .link
}

pub(super) async fn confirm(flows: &AccountFlows<Hooks>, link: &str, password: &str) -> Activation {
    flows
        .confirm_activation(link, password, source(), &"confirm")
        .await
        .expect("confirm")
}

/// The slots `name`'s activation allowance holds.
async fn activation_slots(world: &World, name: &str) -> usize {
    let account = find(world, name).await.expect("the account").id();
    let accounts = world.accounts.clone();
    let subject = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        VerificationSubject::account_of(hold(&accounts, auth, account).await.auth())
    })
    .await
    .expect("subject");
    world
        .cooldowns
        .slots(
            &aster_forge_auth::flows::ACTIVATION,
            CooldownSubject::Subject(&subject),
        )
        .await
        .expect("slots")
        .len()
}

async fn standing(world: &World, name: &str) -> String {
    find(world, name)
        .await
        .expect("the account")
        .standing()
        .as_str()
        .to_owned()
}

/// The confirmation rows: a dead or malformed link (no hash), a wrong password (counted), the
/// backoff (no hash), the right password (activated, a first factor, the address proven, the
/// allowance cleared, the link spent).
pub(super) async fn the_activation_needs_the_password(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    registered(&world, "alice").await;
    let link = last_link(&world, "alice@example.com").await;
    assert!(matches!(
        confirm(&flows, "not a link", PASSWORD).await,
        Activation::LinkNotValid
    ));
    assert!(matches!(
        confirm(&flows, &"A".repeat(43), PASSWORD).await,
        Activation::LinkNotValid
    ));
    assert!(
        matches!(
            confirm(&flows, &link, "wrong password").await,
            Activation::WrongPassword
        ),
        "D1: the link alone does not activate"
    );
    assert_eq!(standing(&world, "alice").await, "awaiting_activation");
    let alice = find(&world, "alice").await.expect("alice").id();
    assert_eq!(
        world
            .audits()
            .await
            .iter()
            .filter(
                |(event, account, context)| *event == AccountEvent::ActivationFailed
                    && *account == alice
                    && *context == "confirm"
            )
            .count(),
        1,
        "the wrong password is audited"
    );
    let activated = confirm(&flows, &link, PASSWORD).await;
    assert!(
        matches!(activated, Activation::Activated(_)),
        "the right password activates: {activated:?}"
    );
    assert_eq!(standing(&world, "alice").await, "proven");
    assert_eq!(
        find(&world, "alice")
            .await
            .expect("alice")
            .registration_expires_at(),
        None,
        "activated: its registration is no longer pending"
    );
    assert!(
        world
            .audits()
            .await
            .iter()
            .any(|(event, _, _)| *event == AccountEvent::Activated),
        "the activation is audited"
    );
    assert!(
        matches!(
            confirm(&flows, &link, PASSWORD).await,
            Activation::LinkNotValid
        ),
        "the link is spent"
    );

    // The backoff: three wrong passwords, then even the right one is refused unhashed.
    registered(&world, "bobby").await;
    let bob_link = last_link(&world, "bobby@example.com").await;
    for _ in 0..3 {
        assert!(matches!(
            confirm(&flows, &bob_link, "wrong").await,
            Activation::WrongPassword
        ));
    }
    assert!(
        matches!(
            confirm(&flows, &bob_link, PASSWORD).await,
            Activation::Backoff { .. }
        ),
        "the backoff runs"
    );
    assert_eq!(standing(&world, "bobby").await, "awaiting_activation");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The activation clears the account's activation allowance: a new account asking again at once
/// would be refused by its one-an-hour window; once activated, that window is free.
pub(super) async fn the_activation_clears_the_allowance(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    registered(&world, "alice").await;
    let slots = || activation_slots(&world, "alice");
    assert_eq!(slots().await, 1, "the registration's mail took a slot");
    let link = last_link(&world, "alice@example.com").await;
    assert!(matches!(
        confirm(&flows, &link, PASSWORD).await,
        Activation::Activated(_)
    ));
    assert_eq!(slots().await, 0, "the activation cleared the allowance");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A live link is refused, recorded and nothing else written, when the account is disabled, has
/// another address, is no longer awaiting activation, or the product does not admit it; a wrong
/// password on it then records nothing (47, #676 B2 Q1: only an activation the account would take
/// records its wrong passwords).
pub(super) async fn a_live_link_is_refused_for_a_changed_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let changes: [(&str, String); 3] = [
        (
            "dora",
            format!("UPDATE {ACCOUNTS_TABLE} SET status = 'disabled' WHERE username = 'dora'"),
        ),
        (
            "erin",
            format!(
                "UPDATE {ACCOUNTS_TABLE} SET email = 'moved@example.com' WHERE username = 'erin'"
            ),
        ),
        (
            "fred",
            format!(
                "UPDATE {ACCOUNTS_TABLE} SET email_standing = 'assumed' WHERE username = 'fred'"
            ),
        ),
    ];
    for (name, change) in &changes {
        registered(&world, name).await;
        let link = last_link(&world, &format!("{name}@example.com")).await;
        world.db.execute_sql(change).await.expect("change");
        let wrong = confirm(&flows, &link, "wrong password").await;
        assert!(
            matches!(wrong, Activation::WrongPassword),
            "{name}: {wrong:?}"
        );
        assert!(
            matches!(
                confirm(&flows, &link, PASSWORD).await,
                Activation::LinkNotValid
            ),
            "{name}: refused"
        );
    }

    registered(&world, "gina").await;
    let gina = last_link(&world, "gina@example.com").await;
    let gina_id = find(&world, "gina").await.expect("gina").id();
    world
        .hooks
        .0
        .not_admitted
        .lock()
        .expect("admission")
        .insert(gina_id);
    assert!(
        matches!(
            confirm(&flows, &gina, PASSWORD).await,
            Activation::LinkNotValid
        ),
        "not admitted"
    );
    assert_eq!(
        standing(&world, "gina").await,
        "awaiting_activation",
        "nothing written"
    );
    let refused = world
        .audits()
        .await
        .iter()
        .filter(|(event, _, _)| *event == AccountEvent::ActivationRefused)
        .count();
    assert_eq!(refused, 4, "every refusal is recorded");
    window_ended_records_no_wrong_password(&world, &flows).await;
    // The link was not spent: admitted again, it activates.
    world
        .hooks
        .0
        .not_admitted
        .lock()
        .expect("admission")
        .remove(&gina_id);
    assert!(matches!(
        confirm(&flows, &gina, PASSWORD).await,
        Activation::Activated(_)
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A wrong password on a link still live after the account's registration window ended (47,
/// #676 Q4) records nothing, and no wrong password before it did either (the accounts of
/// `a_live_link_is_refused_for_a_changed_account` would all refuse their activation).
async fn window_ended_records_no_wrong_password(world: &World, flows: &AccountFlows<Hooks>) {
    registered(world, "hank").await;
    let hank = last_link(world, "hank@example.com").await;
    let backend = world.db.get_database_backend();
    let placeholder = if backend == DatabaseBackend::Postgres {
        "$1"
    } else {
        "?"
    };
    world
        .db
        .execute_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "UPDATE {ACCOUNTS_TABLE} SET registration_expires_at = {placeholder} \
                 WHERE username = 'hank'"
            ),
            [at(T0 + 5).into()],
        ))
        .await
        .expect("an ended window");
    world.clock.set(at(T0 + 10));
    let wrong = confirm(flows, &hank, "wrong password").await;
    assert!(
        matches!(wrong, Activation::WrongPassword),
        "hank: {wrong:?}"
    );
    assert!(
        !world
            .audits()
            .await
            .iter()
            .any(|(event, _, _)| *event == AccountEvent::ActivationFailed),
        "no wrong password recorded for an activation the account refuses"
    );
}

/// With password sign-in off: no registration mail and no resend (`Disabled`), and a link mailed
/// before still activates with the password, answering "sign in another way".
pub(super) async fn password_sign_in_off_activates_without_a_sign_in(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, worker) = world.flows();
    // A running worker: a resend the policy let through would be accepted (`Ok`), not refused
    // for want of a worker.
    let running = start(worker);
    registered(&world, "alice").await;
    let link = last_link(&world, "alice@example.com").await;
    flows.set_policy(policy(PasswordSignIn::Disabled));
    assert!(
        matches!(
            register_as(
                &world,
                &flows,
                "bobby",
                "bobby@example.com",
                Product::Commits
            )
            .await,
            Err(NotRegistered::Flow(FlowError::Disabled))
        ),
        "no local registration while password sign-in is off"
    );
    assert!(
        matches!(
            register_as(
                &world,
                &flows,
                "carol",
                "alice@example.com",
                Product::Commits
            )
            .await,
            Err(NotRegistered::Flow(FlowError::Disabled))
        ),
        "nor with a taken address: without activation it is not hidden"
    );
    assert_eq!(
        flows.request_activation("alice", &REQUEST, "request"),
        Err(RequestRefused::Disabled),
        "no activation resend while password sign-in is off"
    );
    assert!(
        matches!(
            confirm(&flows, &link, "wrong").await,
            Activation::WrongPassword
        ),
        "D1 holds: the password is still needed"
    );
    assert!(matches!(
        confirm(&flows, &link, PASSWORD).await,
        Activation::ActivatedSignInAnotherWay
    ));
    assert_eq!(standing(&world, "alice").await, "proven");
    running.drain().await;
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A dead link is refused before the password is checked: wrong passwords on dead links count
/// nothing against the account's backoff (three would start it), so the live link then activates.
pub(super) async fn a_dead_link_checks_no_password(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    registered(&world, "alice").await;
    let link = last_link(&world, "alice@example.com").await;
    let dead = link
        .strip_prefix('A')
        .map_or_else(|| format!("A{}", &link[1..]), |rest| format!("B{rest}"));
    for _ in 0..3 {
        assert!(matches!(
            confirm(&flows, &dead, "wrong").await,
            Activation::LinkNotValid
        ));
    }
    let activated = confirm(&flows, &link, PASSWORD).await;
    assert!(
        matches!(activated, Activation::Activated(_)),
        "no backoff: the dead links hashed nothing: {activated:?}"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// An account whose stored username the verifier's policy no longer parses cannot activate: "link
/// not valid", not "wrong password", and nothing is written.
pub(super) async fn an_unparseable_username_cannot_activate(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    registered(&world, "henry").await;
    let link = last_link(&world, "henry@example.com").await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET username = 'hx' WHERE username = 'henry'"
        ))
        .await
        .expect("rename");
    let answer = confirm(&flows, &link, PASSWORD).await;
    assert!(
        matches!(answer, Activation::LinkNotValid),
        "the username does not parse: {answer:?}"
    );
    assert!(
        !world
            .audits()
            .await
            .iter()
            .any(|(event, _, _)| *event == AccountEvent::ActivationFailed),
        "not a wrong password"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The session version moving between the password check and the lock refuses the link
/// (`PostgreSQL` and `MySQL`): the product's transaction holds the account and bumps it; the
/// confirmation waits for the lock (seen in the lock-wait view), then finds the version moved.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_session_version_moved_meanwhile_refuses(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    let link = last_link(&world, "alice@example.com").await;
    let mut connections = independent_connections(&database, 2).await;
    let confirm_db = connections.pop().expect("confirm");
    let holder = connections.pop().expect("holder");
    let ready = ready_on(&confirm_db, &world.clock).await;
    let (confirming, _worker) = AccountFlows::new(
        flow_stores(&ready, &confirm_db, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
    );
    let session = Session::of(&confirm_db).await.unwrap().expect("not SQLite");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET session_version = session_version + 1 WHERE username = 'alice'"
        ))
        .await
        .expect("bump");
    let mut task = tokio::spawn(async move {
        confirming
            .confirm_activation(&link, PASSWORD, source(), &"confirm")
            .await
            .expect("confirm")
    });
    wait_for_lock_waiter(&world.db, &[session], &mut task, "the confirmation waits").await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    let answer = task.await.expect("task");
    assert!(
        matches!(answer, Activation::LinkNotValid),
        "the version moved: {answer:?}"
    );
    assert_eq!(standing(&world, "alice").await, "awaiting_activation");
    holder.close().await.expect("close");
    confirm_db.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A link spent between the confirmation's lookup and its lock (another confirmation, say) rolls
/// the activation back (`PostgreSQL` and `MySQL`): the product's transaction holds the account and
/// spends the link; the confirmation found it live and waits for the lock; once it gets it, the
/// account still awaits activation, so it proves the address and clears the allowance, then finds
/// the link gone and rolls both back. "Link not valid", nothing written.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_link_spent_meanwhile_rolls_back(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    let link = last_link(&world, "alice@example.com").await;
    let mut connections = independent_connections(&database, 2).await;
    let confirm_db = connections.pop().expect("confirm");
    let holder = connections.pop().expect("holder");
    let ready = ready_on(&confirm_db, &world.clock).await;
    let (confirming, _worker) = AccountFlows::new(
        flow_stores(&ready, &confirm_db, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
    );
    let session = Session::of(&confirm_db).await.unwrap().expect("not SQLite");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET updated_at = updated_at WHERE username = 'alice'"
        ))
        .await
        .expect("hold the account");
    holding
        .execute_sql(
            "UPDATE aster_forge_auth_verification_tokens SET attempts_left = 0 \
             WHERE purpose = 'com.astercosm.forge.auth.activation'",
        )
        .await
        .expect("spend the link");
    let mut task = tokio::spawn(async move {
        confirming
            .confirm_activation(&link, PASSWORD, source(), &"confirm")
            .await
            .expect("confirm")
    });
    wait_for_lock_waiter(&world.db, &[session], &mut task, "the confirmation waits").await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    let answer = task.await.expect("task");
    assert!(
        matches!(answer, Activation::LinkNotValid),
        "the link is gone: {answer:?}"
    );
    assert_eq!(
        standing(&world, "alice").await,
        "awaiting_activation",
        "the proof rolled back with the spent link"
    );
    assert_eq!(
        activation_slots(&world, "alice").await,
        1,
        "the cleared allowance rolled back with the spent link"
    );
    holder.close().await.expect("close");
    confirm_db.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Two confirmations of one link with the right password, both waiting for the account's lock
/// (`PostgreSQL` and `MySQL`): exactly one activates; the other finds the account activated under
/// the lock and answers "link not valid".
#[cfg(feature = "database-container-tests")]
pub(super) async fn two_confirmations_of_one_link_activate_once(backend: Backend) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    let link = last_link(&world, "alice@example.com").await;
    let mut connections = independent_connections(&database, 3).await;
    let holder = connections.pop().expect("holder");
    let mut sessions = Vec::new();
    let mut tasks = Vec::new();
    for confirm_db in connections {
        let ready = ready_on(&confirm_db, &world.clock).await;
        let (confirming, _worker) = AccountFlows::new(
            flow_stores(&ready, &confirm_db, &world.second_factors),
            world.credentials.clone(),
            world.hooks.clone(),
            policy(PasswordSignIn::Enabled),
            world.mail_wakeup.clone(),
            world.tasks.clone(),
        );
        sessions.push(Session::of(&confirm_db).await.unwrap().expect("not SQLite"));
        tasks.push((confirming, confirm_db));
    }
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET updated_at = updated_at WHERE username = 'alice'"
        ))
        .await
        .expect("hold the account");
    let handles: Vec<_> = tasks
        .into_iter()
        .map(|(confirming, confirm_db)| {
            let link = link.clone();
            tokio::spawn(async move {
                let answer = confirming
                    .confirm_activation(&link, PASSWORD, source(), &"confirm")
                    .await
                    .expect("confirm");
                confirm_db.close().await.expect("close");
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
    wait_for_lock_waiter(&world.db, &sessions, &mut both, "both confirmations wait").await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    let answers = both.await;
    assert_eq!(
        answers
            .iter()
            .filter(|answer| matches!(answer, Activation::Activated(_)))
            .count(),
        1,
        "exactly one activates: {answers:?}"
    );
    assert_eq!(
        answers
            .iter()
            .filter(|answer| matches!(answer, Activation::LinkNotValid))
            .count(),
        1,
        "the other finds the link spent: {answers:?}"
    );
    assert_eq!(standing(&world, "alice").await, "proven");
    holder.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
