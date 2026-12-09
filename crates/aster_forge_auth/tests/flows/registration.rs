//! Registration (§3.2): one transaction that claims the name and inserts the account or holds the
//! name, then one mail queued after the commit; a taken address answered as a free one.

use std::num::NonZeroU32;

use aster_forge_auth::PasswordHash;
use aster_forge_auth::accounts::{Created, NewAccount, NewStanding};
use aster_forge_auth::flows::FlowError;
use aster_forge_db::DbError;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::login::LoginIdentifier;

use super::*;

pub(super) const PASSWORD: &str = "correct horse battery";

/// What a registration answered.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Answer {
    /// "Check your mail": the address was free, or taken.
    CheckYourMail,
    UsernameTaken,
}

/// Why a test registration failed.
#[derive(Debug)]
pub(super) enum NotRegistered {
    Flow(FlowError<HookFailed>),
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

/// Registers `name` with `email` awaiting activation as a product does: one transaction (the
/// account and its activation mail, or the name held and the owner's notice), then the mail
/// queued after the commit. `fail` makes the product's callback fail at the end, so everything
/// rolls back.
pub(super) async fn register_as(
    world: &World,
    flows: &AccountFlows<Hooks>,
    name: &str,
    email: &str,
    fail: bool,
) -> Result<Answer, NotRegistered> {
    let username = UsernamePolicy::ASCII_4_TO_16.parse(name).expect("username");
    let email = NormalizedEmail::parse(email).expect("address");
    let hash: PasswordHash = hasher().hash_password(PASSWORD).await.expect("hash");
    let new = NewAccount {
        username: &username,
        email: &email,
        password: &hash,
        standing: NewStanding::AwaitingActivation,
        must_change_password: false,
    };
    let accounts = world.accounts.clone();
    let mail = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let mail = match accounts
            .create(auth, new)
            .await
            .map_err(|error| NotRegistered::Flow(FlowError::Accounts(error)))?
        {
            Created::Held(created) => Some(
                flows
                    .activation_mail(&created)
                    .map_err(NotRegistered::Flow)?,
            ),
            Created::EmailTaken(taken) => Some(
                flows
                    .hold_taken_address_in(taken)
                    .await
                    .map_err(NotRegistered::Flow)?,
            ),
            Created::UsernameTaken => None,
        };
        if fail {
            return Err(NotRegistered::ProductFailed);
        }
        Ok(mail)
    })
    .await?;
    Ok(match mail {
        Some(mail) => {
            flows.queue_registration_mail(mail, "register");
            Answer::CheckYourMail
        }
        None => Answer::UsernameTaken,
    })
}

/// Registers `name` (`<name>@example.com`) through a fresh worker, waits for its delivery, and
/// asserts the activation link was mailed.
pub(super) async fn registered(world: &World, name: &str) {
    let to = format!("{name}@example.com");
    assert_eq!(
        answer(world, name, &to).await,
        Answer::CheckYourMail,
        "{name}"
    );
    assert!(
        world
            .hooks
            .mails()
            .iter()
            .any(|sent| sent.flow == MailFlow::Activation && sent.to == to),
        "{name}: the activation link was mailed"
    );
}

/// Registers `name` with `email` through a fresh worker and waits for its delivery.
async fn answer(world: &World, name: &str, email: &str) -> Answer {
    let (flows, worker) = world.flows();
    let running = start(worker);
    let answer = register_as(world, &flows, name, email, false)
        .await
        .expect("registered");
    running.drain().await;
    answer
}

/// The live account `name`, if any.
pub(super) async fn find(world: &World, name: &str) -> Option<Account> {
    world
        .accounts
        .find_login_in(
            &world.db,
            &LoginIdentifier::parse(name, &UsernamePolicy::ASCII_4_TO_16).expect("identifier"),
        )
        .await
        .expect("find")
        .map(|login| login.account().clone())
}

fn mails_of(world: &World, flow: MailFlow, to: &str) -> usize {
    world
        .hooks
        .mails()
        .iter()
        .filter(|sent| sent.flow == flow && sent.to == to)
        .count()
}

/// The activation mail is delivered after the commit, audited with the registration's context; a
/// registration that rolls back leaves no account, no mail, and its name and address free.
pub(super) async fn registration_mails_the_link_after_the_commit(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    assert!(
        world.hooks.audits().iter().any(|(event, _, context)| *event
            == AccountEvent::ActivationMailed
            && *context == "register"),
        "the mail is audited with the registration's context"
    );

    let (flows, worker) = world.flows();
    let running = start(worker);
    assert!(matches!(
        register_as(&world, &flows, "carol", "carol@example.com", true).await,
        Err(NotRegistered::ProductFailed)
    ));
    running.drain().await;
    assert!(find(&world, "carol").await.is_none(), "no account");
    assert_eq!(
        mails_of(&world, MailFlow::Activation, "carol@example.com"),
        0,
        "nothing was queued"
    );
    registered(&world, "carol").await;
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// With no worker running the registration still commits and answers alike; its mail is lost,
/// and "send the activation mail again" recovers it.
pub(super) async fn a_stopped_worker_still_registers_and_a_resend_mails(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _not_running) = world.flows();
    assert_eq!(
        register_as(&world, &flows, "alice", "alice@example.com", false)
            .await
            .expect("registered"),
        Answer::CheckYourMail
    );
    let alice = find(&world, "alice").await.expect("the account committed");
    assert_eq!(alice.standing().as_str(), "awaiting_activation");
    assert!(world.hooks.mails().is_empty(), "the mail was lost");
    deliver(&world, &[(MailFlow::Activation, "alice")]).await;
    assert_eq!(
        mails_of(&world, MailFlow::Activation, "alice@example.com"),
        1,
        "the resend mails the link"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The probe "register (name, an address), then the name again" answers alike whether the address
/// was free or taken: "check your mail", then "username taken" (design §5.1, 47 2026-12-09). The
/// taken address's owner gets a notice. Once the hold expired, upkeep deletes it and the
/// placeholders every registration leaves, keeps a live hold, and the name registers again.
pub(super) async fn a_taken_address_holds_the_name(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;

    // Free address, then the name again.
    assert_eq!(
        answer(&world, "carol", "carol@example.com").await,
        Answer::CheckYourMail
    );
    assert_eq!(
        answer(&world, "carol", "carol2@example.com").await,
        Answer::UsernameTaken
    );
    // Taken address, then the name again: the same answers.
    assert_eq!(
        answer(&world, "bobby", "alice@example.com").await,
        Answer::CheckYourMail
    );
    assert!(find(&world, "bobby").await.is_none(), "no account");
    assert_eq!(
        mails_of(&world, MailFlow::AddressTaken, "alice@example.com"),
        1,
        "the owner is told"
    );
    assert_eq!(
        answer(&world, "bobby", "bobby@example.com").await,
        Answer::UsernameTaken,
        "the hold answers as an account would"
    );

    // The hold lives as long as an activation link (an hour here).
    world.clock.set(at(T0 + 3600));
    assert_eq!(
        answer(&world, "erin", "alice@example.com").await,
        Answer::CheckYourMail,
        "a hold taken now"
    );
    let deleted = world
        .accounts
        .delete_expired_holds(NonZeroU32::new(100).expect("limit"))
        .await
        .expect("upkeep");
    assert_eq!(
        deleted, 3,
        "alice's and carol's placeholders and bobby's expired hold; erin's lives"
    );
    assert_eq!(
        answer(&world, "erin", "erin@example.com").await,
        Answer::UsernameTaken,
        "a live hold survives the upkeep"
    );
    assert_eq!(
        answer(&world, "bobby", "bobby@example.com").await,
        Answer::CheckYourMail,
        "an expired hold frees the name"
    );
    assert!(find(&world, "bobby").await.is_some());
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
    registered(&world, "alice").await;
    let registered_mails = world.hooks.mails().len();
    for minute in 0..5 {
        world.clock.set(at(T0 + 3600 + 60 * minute));
        assert_eq!(
            answer(&world, &format!("probe{minute}"), "alice@example.com").await,
            Answer::CheckYourMail
        );
    }
    assert_eq!(
        mails_of(&world, MailFlow::AddressTaken, "alice@example.com"),
        1,
        "a flood mails one notice an hour"
    );
    assert_eq!(world.hooks.mails().len(), registered_mails + 1);
    deliver(&world, &[(MailFlow::Activation, "alice")]).await;
    assert_eq!(
        mails_of(&world, MailFlow::Activation, "alice@example.com"),
        2,
        "the owner's activation resend still goes: the notices took none of it"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A registration of a name another registration holds, still uncommitted, waits for it and then
/// answers "username taken", as it would for an account being inserted (`PostgreSQL` and `MySQL`;
/// `SQLite` serializes writers). Without the claim first, `PostgreSQL` would not see the
/// uncommitted hold and the second registration would create the account.
#[cfg(feature = "database-container-tests")]
pub(super) async fn a_concurrent_registration_of_a_held_name_waits(backend: Backend) {
    use aster_forge_db::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;
    use tokio::sync::Notify;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    let mut connections = independent_connections(&database, 2).await;
    let second = connections.pop().expect("second");
    let first = connections.pop().expect("first");
    let (first_ready, second_ready) = (
        ready_on(&first, &world.clock).await,
        ready_on(&second, &world.clock).await,
    );
    let (flows, _worker) = AccountFlows::new(
        flow_stores(&first_ready),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
    );
    let first_accounts = AccountStore::connect(&first_ready).expect("accounts");
    let (held, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let hash: PasswordHash = hasher().hash_password(PASSWORD).await.expect("hash");
    let holding = {
        let (held, release, hash) = (held.clone(), release.clone(), hash.clone());
        tokio::spawn(async move {
            let username = UsernamePolicy::ASCII_4_TO_16.parse("bobby").expect("name");
            let email = NormalizedEmail::parse("alice@example.com").expect("address");
            let mail = with_transaction(&AuthConnection::new(&first), async |auth| {
                let Created::EmailTaken(taken) = first_accounts
                    .create(
                        auth,
                        NewAccount {
                            username: &username,
                            email: &email,
                            password: &hash,
                            standing: NewStanding::AwaitingActivation,
                            must_change_password: false,
                        },
                    )
                    .await
                    .map_err(FlowError::<HookFailed>::Accounts)?
                else {
                    panic!("alice's address is taken");
                };
                let mail = flows.hold_taken_address_in(taken).await?;
                held.notify_one();
                release.notified().await;
                Ok::<_, FlowError<HookFailed>>(mail)
            })
            .await
            .expect("the hold commits");
            // No worker runs: the notice is lost, as the test needs no mail.
            flows.queue_registration_mail(mail, "register");
            first.close().await.expect("close");
        })
    };
    held.notified().await;
    let session = Session::of(&second).await.unwrap().expect("not SQLite");
    let second_accounts = AccountStore::connect(&second_ready).expect("accounts");
    let mut task = tokio::spawn(async move {
        let username = UsernamePolicy::ASCII_4_TO_16.parse("bobby").expect("name");
        let email = NormalizedEmail::parse("bobby@example.com").expect("address");
        let taken = with_transaction(&AuthConnection::new(&second), async |auth| {
            Ok::<_, aster_forge_auth::accounts::AccountStoreError>(matches!(
                second_accounts
                    .create(
                        auth,
                        NewAccount {
                            username: &username,
                            email: &email,
                            password: &hash,
                            standing: NewStanding::AwaitingActivation,
                            must_change_password: false,
                        },
                    )
                    .await?,
                Created::UsernameTaken
            ))
        })
        .await
        .expect("create");
        second.close().await.expect("close");
        taken
    });
    wait_for_lock_waiter(
        &world.db,
        &[session],
        &mut task,
        "the second registration waits",
    )
    .await;
    release.notify_one();
    holding.await.expect("holding");
    assert!(
        task.await.expect("task"),
        "the held name answers \"username taken\""
    );
    assert!(find(&world, "bobby").await.is_none(), "no account");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
