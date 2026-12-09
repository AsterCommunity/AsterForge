//! Registration's activation mail, the taken-address notice and the activation itself (§3.2).

use std::net::IpAddr;

use aster_forge_auth::PasswordHash;
use aster_forge_auth::accounts::{Created, NewAccount, NewStanding};
use aster_forge_auth::flows::{Activation, ActivationMail, FlowError};
use aster_forge_db::DbError;
use aster_forge_db::ExecuteSql as _;
use aster_forge_validation::email::NormalizedEmail;

use super::*;

const PASSWORD: &str = "correct horse battery";

fn source() -> IpAddr {
    "192.0.2.1".parse().expect("address")
}

/// Why a test registration did not register.
#[derive(Debug)]
enum NotRegistered {
    Flow(FlowError<HookFailed>),
    Taken,
    ProductFailed,
}

impl From<DbError> for NotRegistered {
    fn from(error: DbError) -> Self {
        Self::Flow(FlowError::Database(error))
    }
}

impl std::fmt::Display for NotRegistered {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("not registered")
    }
}

/// Registers `name` (`<name>@example.com`) awaiting activation in one transaction with the
/// activation mail, as a product does. `fail` makes the product's callback fail after the mail,
/// so everything rolls back.
async fn register(
    world: &World,
    flows: &AccountFlows<Hooks>,
    name: &str,
    fail: bool,
) -> Result<ActivationMail, NotRegistered> {
    let username = UsernamePolicy::ASCII_4_TO_16.parse(name).expect("username");
    let email = NormalizedEmail::parse(&format!("{name}@example.com")).expect("address");
    let hash: PasswordHash = hasher().hash_password(PASSWORD).await.expect("hash");
    let new = NewAccount {
        username: &username,
        email: &email,
        password: &hash,
        standing: NewStanding::AwaitingActivation,
        must_change_password: false,
    };
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let created = accounts
            .create(auth, new)
            .await
            .map_err(|error| NotRegistered::Flow(FlowError::Accounts(error)))?;
        let Created::Held(held) = created else {
            return Err(NotRegistered::Taken);
        };
        let mailed = flows
            .send_activation_in(held, &"register")
            .await
            .map_err(NotRegistered::Flow)?;
        if fail {
            return Err(NotRegistered::ProductFailed);
        }
        Ok(mailed)
    })
    .await
}

/// Registers `name` and asserts its activation link was mailed: what a product passes on to its
/// answer ("check your mail").
async fn registered(world: &World, flows: &AccountFlows<Hooks>, name: &str) {
    let mailed = register(world, flows, name, false)
        .await
        .expect("registered");
    assert_eq!(
        mailed,
        ActivationMail::Mailed,
        "{name}: the activation link was mailed"
    );
}

/// The link of the last mail to `to`.
fn last_link(hooks: &Hooks, to: &str) -> String {
    hooks
        .mails()
        .into_iter()
        .rev()
        .find(|sent| sent.to == to)
        .expect("a mail")
        .link
}

async fn confirm(flows: &AccountFlows<Hooks>, link: &str, password: &str) -> Activation {
    flows
        .confirm_activation(link, password, source(), &"confirm")
        .await
        .expect("confirm")
}

async fn standing(world: &World, name: &str) -> String {
    world
        .accounts
        .find_login_in(
            &world.db,
            &aster_forge_validation::login::LoginIdentifier::parse(
                name,
                &UsernamePolicy::ASCII_4_TO_16,
            )
            .expect("identifier"),
        )
        .await
        .expect("find")
        .expect("the account")
        .account()
        .standing()
        .as_str()
        .to_owned()
}

/// Registration mails the activation link in its own transaction, audited; a registration that
/// rolls back leaves no account and a link that activates nothing.
pub(super) async fn registration_mails_the_link_with_the_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    assert!(matches!(
        register(&world, &flows, "alice", false).await,
        Ok(ActivationMail::Mailed)
    ));
    let mails = world.hooks.mails();
    assert_eq!(mails.len(), 1);
    assert_eq!(mails[0].flow, MailFlow::Activation);
    assert_eq!(mails[0].to, "alice@example.com");
    assert!(
        world.hooks.audits().iter().any(|(event, _, context)| *event
            == AccountEvent::ActivationMailed
            && *context == "register"),
        "the mail is audited"
    );

    assert!(matches!(
        register(&world, &flows, "carol", true).await,
        Err(NotRegistered::ProductFailed)
    ));
    let rolled_back = last_link(&world.hooks, "carol@example.com");
    assert!(
        matches!(
            confirm(&flows, &rolled_back, PASSWORD).await,
            Activation::LinkNotValid
        ),
        "the rolled-back registration's link activates nothing"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The confirmation rows: a dead or malformed link (no hash), a wrong password (counted), the
/// backoff (no hash), the right password (activated, a first factor, the address proven, the
/// allowance cleared, the link spent).
pub(super) async fn the_activation_needs_the_password(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    registered(&world, &flows, "alice").await;
    let link = last_link(&world.hooks, "alice@example.com");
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
    let activated = confirm(&flows, &link, PASSWORD).await;
    assert!(
        matches!(activated, Activation::Activated(_)),
        "the right password activates: {activated:?}"
    );
    assert_eq!(standing(&world, "alice").await, "proven");
    assert!(
        world
            .hooks
            .audits()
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
    registered(&world, &flows, "bobby").await;
    let bob_link = last_link(&world.hooks, "bobby@example.com");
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
    registered(&world, &flows, "alice").await;
    let account = world
        .accounts
        .find_login_in(
            &world.db,
            &aster_forge_validation::login::LoginIdentifier::parse(
                "alice",
                &UsernamePolicy::ASCII_4_TO_16,
            )
            .expect("identifier"),
        )
        .await
        .expect("find")
        .expect("alice")
        .account()
        .id();
    let slots = async || {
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
    };
    assert_eq!(slots().await, 1, "the registration's mail took a slot");
    let link = last_link(&world.hooks, "alice@example.com");
    assert!(matches!(
        confirm(&flows, &link, PASSWORD).await,
        Activation::Activated(_)
    ));
    assert_eq!(slots().await, 0, "the activation cleared the allowance");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A live link is refused, recorded and nothing else written, when the account is disabled, has
/// another address, is no longer awaiting activation, or the product does not admit it.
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
        registered(&world, &flows, name).await;
        let link = last_link(&world.hooks, &format!("{name}@example.com"));
        world.db.execute_sql(change).await.expect("change");
        assert!(
            matches!(
                confirm(&flows, &link, PASSWORD).await,
                Activation::LinkNotValid
            ),
            "{name}: refused"
        );
    }
    registered(&world, &flows, "gina").await;
    let gina = last_link(&world.hooks, "gina@example.com");
    let gina_id = world
        .accounts
        .find_login_in(
            &world.db,
            &aster_forge_validation::login::LoginIdentifier::parse(
                "gina",
                &UsernamePolicy::ASCII_4_TO_16,
            )
            .expect("identifier"),
        )
        .await
        .expect("find")
        .expect("gina")
        .account()
        .id();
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
        .hooks
        .audits()
        .iter()
        .filter(|(event, _, _)| *event == AccountEvent::ActivationRefused)
        .count();
    assert_eq!(refused, 4, "every refusal is recorded");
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

/// With password sign-in off: no registration mail and no resend (`Disabled`), and a link mailed
/// before still activates with the password, answering "sign in another way".
pub(super) async fn password_sign_in_off_activates_without_a_sign_in(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, worker) = world.flows();
    // A running worker: a resend the policy let through would be accepted (`Ok`), not refused
    // for want of a worker.
    let running = start(worker);
    registered(&world, &flows, "alice").await;
    let link = last_link(&world.hooks, "alice@example.com");
    flows.set_policy(policy(PasswordSignIn::Disabled));
    assert!(
        matches!(
            register(&world, &flows, "bobby", false).await,
            Err(NotRegistered::Flow(FlowError::Disabled))
        ),
        "no local registration while password sign-in is off"
    );
    assert_eq!(
        flows.request_activation("alice", "request"),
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

/// Registering with a taken address queues a notice to its owner, within the owner's notice
/// allowance (one an hour): a flood mails one notice, and it never uses up the owner's own
/// activation mail. The flood comes after the registration link expired, so the owner's resend
/// needs a new link: had the notices taken the account's activation slots (one new link an
/// hour), it would be refused.
pub(super) async fn taken_address_notices_have_their_own_allowance(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    registered(&world, &flows, "alice").await;
    let registered_mails = world.hooks.mails().len();
    world.clock.set(at(T0 + 3600));
    for minute in 0..5 {
        world.clock.set(at(T0 + 3600 + 60 * minute));
        deliver(&world, &[(MailFlow::AddressTaken, "alice@example.com")]).await;
    }
    let notices = world
        .hooks
        .mails()
        .into_iter()
        .filter(|sent| sent.flow == MailFlow::AddressTaken)
        .count();
    assert_eq!(notices, 1, "a flood mails one notice an hour");
    assert_eq!(world.hooks.mails().len(), registered_mails + 1);
    deliver(&world, &[(MailFlow::Activation, "alice")]).await;
    let activations = world
        .hooks
        .mails()
        .into_iter()
        .filter(|sent| sent.flow == MailFlow::Activation)
        .count();
    assert_eq!(
        activations, 2,
        "the owner's activation resend still goes: the notices took none of it"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The session version moving between the password check and the lock refuses the link
/// (`PostgreSQL` and `MySQL`): the product's transaction holds the account and bumps it; the
/// confirmation waits for the lock (seen in the lock-wait view), then finds the version moved.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_session_version_moved_meanwhile_refuses(backend: Backend) {
    use aster_forge_db::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    registered(&world, &flows, "alice").await;
    let link = last_link(&world.hooks, "alice@example.com");
    let mut connections = independent_connections(&database, 2).await;
    let confirm_db = connections.pop().expect("confirm");
    let holder = connections.pop().expect("holder");
    let ready = ready_on(&confirm_db, &world.clock).await;
    let (confirming, _worker) = AccountFlows::new(
        flow_stores(&ready),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
    );
    let session = Session::of(&confirm_db).await.unwrap().expect("not SQLite");
    let holding = aster_forge_db::transaction::begin(&holder)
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
            .confirm_activation(
                &link,
                PASSWORD,
                "192.0.2.1".parse().expect("address"),
                &"confirm",
            )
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
    use aster_forge_db::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    registered(&world, &flows, "alice").await;
    let link = last_link(&world.hooks, "alice@example.com");
    let mut connections = independent_connections(&database, 2).await;
    let confirm_db = connections.pop().expect("confirm");
    let holder = connections.pop().expect("holder");
    let ready = ready_on(&confirm_db, &world.clock).await;
    let (confirming, _worker) = AccountFlows::new(
        flow_stores(&ready),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
    );
    let session = Session::of(&confirm_db).await.unwrap().expect("not SQLite");
    let holding = aster_forge_db::transaction::begin(&holder)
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
            .confirm_activation(
                &link,
                PASSWORD,
                "192.0.2.1".parse().expect("address"),
                &"confirm",
            )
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
    holder.close().await.expect("close");
    confirm_db.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
