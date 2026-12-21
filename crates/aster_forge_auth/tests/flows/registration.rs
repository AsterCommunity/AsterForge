//! Registration (§3.2): one transaction that claims the name and inserts the account or holds the
//! name, then one mail queued after the commit; a taken address answered as a free one.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::credentials::PasswordHash;
use aster_forge_auth::flows::{
    AfterRegistration, FlowError, NewRegistration, NewStanding, Registration,
};
use aster_forge_auth::sign_in::{FirstFactor, SignInLock};
use aster_forge_db::DbError;
use aster_forge_validation::email::NormalizedEmail;

use super::*;

pub(super) const PASSWORD: &str = "correct horse battery";

/// What a registration answered.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Answer {
    /// "Check your mail": the address was free, or taken.
    CheckYourMail,
    UsernameTaken,
}

/// How the product's callback ends a registration's transaction.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Product {
    Commits,
    Fails,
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
/// queued after the commit. [`Product::Fails`] makes the product's callback fail at the end, so
/// everything rolls back.
pub(super) async fn register_as(
    world: &World,
    flows: &AccountFlows<Hooks>,
    name: &str,
    email: &str,
    product: Product,
) -> Result<Answer, NotRegistered> {
    let username = UsernamePolicy::ASCII_4_TO_16.parse(name).expect("username");
    let email = NormalizedEmail::parse(email).expect("address");
    let hash: PasswordHash = hasher().hash_password(PASSWORD).await.expect("hash");
    let new = NewRegistration {
        username: &username,
        email: &email,
        password: &aster_forge_auth::accounts::test_support::new_password_hash(hash.clone()),
        standing: NewStanding::AwaitingActivation,
        request: &REQUEST,
    };
    let mail = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let mail = match flows
            .register_in(auth, new)
            .await
            .map_err(NotRegistered::Flow)?
        {
            Registration::Created { then, .. } => match then {
                AfterRegistration::Activation(mail) => Some(mail),
                AfterRegistration::SignIn(_) => panic!("awaiting activation: a mail"),
            },
            Registration::AddressTaken(notice) => Some(notice),
            Registration::UsernameTaken => None,
            Registration::EmailTaken => panic!("only an assumed registration answers so"),
        };
        if product == Product::Fails {
            return Err(NotRegistered::ProductFailed);
        }
        Ok(mail)
    })
    .await?;
    Ok(match mail {
        Some(mail) => {
            // The registration committed; a refusal (no worker, a full queue) is reported by
            // `queue_registration_mail` and does not change the answer.
            assert!(matches!(
                flows.queue_registration_mail(mail, "register"),
                Ok(()) | Err(RequestRefused::WorkerStopped | RequestRefused::Full)
            ));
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
            .mails()
            .await
            .iter()
            .any(|sent| sent.flow == MailFlow::Activation && sent.to == to),
        "{name}: the activation link was mailed"
    );
}

/// Registers `name` with `email` through a fresh worker and waits for its delivery.
pub(super) async fn answer(world: &World, name: &str, email: &str) -> Answer {
    let (flows, worker) = world.flows();
    let running = start(worker);
    let answer = register_as(world, &flows, name, email, Product::Commits)
        .await
        .expect("registered");
    running.drain().await;
    answer
}

/// The live account `name`, if any, whatever its standing (the sign-in lookup, `find_login_in`,
/// leaves out an account that may not sign in, such as one awaiting activation).
pub(super) async fn find(world: &World, name: &str) -> Option<Account> {
    let backend = world.db.get_database_backend();
    let placeholder = if backend == DatabaseBackend::Postgres {
        "$1"
    } else {
        "?"
    };
    let rows = world
        .db
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "SELECT id FROM {ACCOUNTS_TABLE} WHERE username = {placeholder} \
                 AND deleted_at IS NULL"
            ),
            [name.into()],
        ))
        .await
        .expect("query");
    let id: i64 = rows.first()?.try_get_by_index(0).expect("id");
    world
        .accounts
        .find_in(&world.db, AccountId::new(id))
        .await
        .expect("find")
}

pub(super) async fn mails_of(world: &World, flow: MailFlow, to: &str) -> usize {
    world
        .mails()
        .await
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
        world.audits().await.iter().any(|(event, _, context)| *event
            == AccountEvent::ActivationMailed
            && *context == "register"),
        "the mail is audited with the registration's context"
    );

    let (flows, worker) = world.flows();
    let running = start(worker);
    assert!(matches!(
        register_as(&world, &flows, "carol", "carol@example.com", Product::Fails).await,
        Err(NotRegistered::ProductFailed)
    ));
    running.drain().await;
    assert!(find(&world, "carol").await.is_none(), "no account");
    assert_eq!(
        mails_of(&world, MailFlow::Activation, "carol@example.com").await,
        0,
        "nothing was queued"
    );
    registered(&world, "carol").await;
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// What one [`AccountFlows::register_in`] answered, without its account.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// An account awaiting activation, with its mail.
    Activation,
    /// An account that may sign in at once, with its first factor.
    SignIn(FirstFactor),
    AddressTaken,
    EmailTaken,
    UsernameTaken,
}

/// Registers `name` with `email` and `standing` through `flows`, in its own transaction, and
/// commits whatever it answered (nothing is queued).
pub(super) async fn register_with(
    world: &World,
    flows: &AccountFlows<Hooks>,
    name: &str,
    email: &str,
    standing: NewStanding,
) -> Result<Outcome, FlowError<HookFailed>> {
    let username = UsernamePolicy::ASCII_4_TO_16.parse(name).expect("username");
    let email = NormalizedEmail::parse(email).expect("address");
    let hash: PasswordHash = hasher().hash_password(PASSWORD).await.expect("hash");
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let new = NewRegistration {
            username: &username,
            email: &email,
            password: &aster_forge_auth::accounts::test_support::new_password_hash(hash.clone()),
            standing,
            request: &REQUEST,
        };
        Ok(match flows.register_in(auth, new).await? {
            Registration::Created { then, .. } => match then {
                AfterRegistration::Activation(_) => Outcome::Activation,
                AfterRegistration::SignIn(first_factor) => Outcome::SignIn(first_factor),
            },
            Registration::AddressTaken(_) => Outcome::AddressTaken,
            Registration::EmailTaken => Outcome::EmailTaken,
            Registration::UsernameTaken => Outcome::UsernameTaken,
        })
    })
    .await
}

/// An assumed registration (activation off, or the instance's first account) creates an account
/// that may sign in at once, without a mail or a registration window, and holds nothing: with a
/// taken address it answers `EmailTaken` (not hidden) and the name registers again.
pub(super) async fn an_assumed_registration_mails_and_holds_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    assert!(matches!(
        register_with(
            &world,
            &flows,
            "alice",
            "alice@example.com",
            NewStanding::Assumed
        )
        .await
        .expect("registered"),
        Outcome::SignIn(_)
    ));
    let alice = find(&world, "alice").await.expect("alice");
    assert_eq!(alice.standing().as_str(), "assumed");
    assert_eq!(alice.registration_expires_at(), None);
    assert!(alice.may_sign_in());
    assert_eq!(
        register_with(
            &world,
            &flows,
            "bobby",
            "alice@example.com",
            NewStanding::Assumed
        )
        .await
        .expect("answered"),
        Outcome::EmailTaken
    );
    assert!(
        matches!(
            register_with(
                &world,
                &flows,
                "bobby",
                "bobby@example.com",
                NewStanding::Assumed
            )
            .await
            .expect("registered"),
            Outcome::SignIn(_)
        ),
        "an assumed registration with a taken address holds no name"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Locks the account `factor` passed for, in its own transaction: the account a pending sign-in
/// waits for, or `None` when it is refused.
async fn lock_factor(world: &World, factor: FirstFactor) -> Option<AccountId> {
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok::<_, aster_forge_auth::accounts::AccountStoreError>(
            match accounts.lock_first_factor(auth, &factor).await? {
                SignInLock::Pending(pending) => Some(pending.account().id()),
                SignInLock::Refused => None,
                SignInLock::AccessReviewInProgress => {
                    panic!("no access review is due after a registration")
                }
            },
        )
    })
    .await
    .expect("lock")
}

/// The first factor of an assumed registration of "bobby" whose transaction then rolled back:
/// the product's own write failed after `register_in`.
async fn rolled_back_factor(world: &World, flows: &AccountFlows<Hooks>) -> FirstFactor {
    let username = UsernamePolicy::ASCII_4_TO_16
        .parse("bobby")
        .expect("username");
    let email = NormalizedEmail::parse("bobby@example.com").expect("address");
    let hash: PasswordHash = hasher().hash_password(PASSWORD).await.expect("hash");
    let rolled_back = std::sync::Mutex::new(None);
    let refused = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let new = NewRegistration {
            username: &username,
            email: &email,
            password: &aster_forge_auth::accounts::test_support::new_password_hash(hash.clone()),
            standing: NewStanding::Assumed,
            request: &REQUEST,
        };
        if let Registration::Created {
            then: AfterRegistration::SignIn(factor),
            ..
        } = flows
            .register_in(auth, new)
            .await
            .map_err(NotRegistered::Flow)?
        {
            *rolled_back.lock().expect("factor") = Some(factor);
        }
        Err::<(), _>(NotRegistered::ProductFailed)
    })
    .await;
    assert!(matches!(refused, Err(NotRegistered::ProductFailed)));
    rolled_back
        .into_inner()
        .expect("factor")
        .expect("a first factor before the rollback")
}

/// An assumed registration's first factor signs the new account in without a second hash
/// (#682): it locks as a password sign-in's would, for the new account at its first session
/// version. A registration awaiting activation gets its mail instead (`register_as`). A factor of
/// a registration that rolled back finds no account, until the next account gets its id (`SQLite`
/// reuses it): why the factor is valid only once the registration committed. One given before the
/// account's sessions were ended is refused, as any first factor is.
pub(super) async fn an_assumed_registration_signs_in_with_its_first_factor(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let Outcome::SignIn(first_factor) = register_with(
        &world,
        &flows,
        "alice",
        "alice@example.com",
        NewStanding::Assumed,
    )
    .await
    .expect("registered") else {
        panic!("an assumed account may sign in at once");
    };
    let alice = find(&world, "alice").await.expect("alice");
    assert_eq!(first_factor.account(), alice.id());
    assert_eq!(first_factor.session_version(), alice.session_version());
    assert_eq!(
        lock_factor(&world, first_factor).await,
        Some(alice.id()),
        "the factor signs the new account in"
    );

    // Rolled back: the factor names an account that never committed.
    let factor = rolled_back_factor(&world, &flows).await;
    assert_eq!(
        lock_factor(&world, factor).await,
        None,
        "no account to sign in"
    );
    // Why the factor is valid only after the commit: the next account may get the rolled-back
    // id, at the same session version. `SQLite` reuses it, so the kept factor signs that account
    // in; `PostgreSQL` and `MySQL` never hand out a rolled-back id again.
    let Outcome::SignIn(_) = register_with(
        &world,
        &flows,
        "dave",
        "dave@example.com",
        NewStanding::Assumed,
    )
    .await
    .expect("registered") else {
        panic!("an assumed account may sign in at once");
    };
    let dave = find(&world, "dave").await.expect("dave");
    let reused = matches!(backend, Backend::Sqlite);
    assert_eq!(dave.id() == factor.account(), reused, "the rolled-back id");
    assert_eq!(
        lock_factor(&world, factor).await,
        reused.then_some(dave.id()),
        "a factor kept from a rolled-back attempt signs in whoever got its id"
    );

    // Ended sessions: an administrator's "sign out everywhere" moves the version.
    let (flows_admin, _worker) = world.flows();
    let Outcome::SignIn(carol_factor) = register_with(
        &world,
        &flows_admin,
        "carol",
        "carol@example.com",
        NewStanding::Assumed,
    )
    .await
    .expect("registered") else {
        panic!("an assumed account may sign in at once");
    };
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET session_version = session_version + 1 \
             WHERE username = 'carol'"
        ))
        .await
        .expect("sessions ended");
    assert_eq!(
        lock_factor(&world, carol_factor).await,
        None,
        "a factor from before the sessions ended is refused"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// With password sign-in off there is no local registration: both standings are refused with
/// `Disabled` before anything is written, and the name and address stay free.
pub(super) async fn password_sign_in_off_refuses_every_registration(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows_with(policy(PasswordSignIn::Disabled));
    for standing in [NewStanding::AwaitingActivation, NewStanding::Assumed] {
        let refused = register_with(&world, &flows, "alice", "alice@example.com", standing).await;
        assert!(matches!(refused, Err(FlowError::Disabled)), "{refused:?}");
    }
    assert!(find(&world, "alice").await.is_none(), "no account");
    assert!(
        !world.accounts.any_ever_in(&world.db).await.expect("any"),
        "nothing was written"
    );
    let (flows, _worker) = world.flows();
    assert!(
        matches!(
            register_with(
                &world,
                &flows,
                "alice",
                "alice@example.com",
                NewStanding::Assumed
            )
            .await
            .expect("registered"),
            Outcome::SignIn(_)
        ),
        "the name was never claimed"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The registration window is the policy's at each registration (#681): after `set_policy` with
/// another window the next registration, with a free address or a taken one, gets the new one,
/// and one made before keeps the end it was given. The upkeep removes each at its own end.
pub(super) async fn the_registration_window_follows_the_policy(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _worker) = world.flows();
    let awaiting = NewStanding::AwaitingActivation;
    assert_eq!(
        register_with(&world, &flows, "alice", "alice@example.com", awaiting)
            .await
            .expect("registered"),
        Outcome::Activation
    );
    flows.set_policy(
        policy(PasswordSignIn::Enabled)
            .with_registration_window(RegistrationWindow::secs::<7200>()),
    );
    world.clock.set(at(T0 + 10));
    assert_eq!(
        register_with(&world, &flows, "bobby", "bobby@example.com", awaiting)
            .await
            .expect("registered"),
        Outcome::Activation
    );
    assert_eq!(
        register_with(&world, &flows, "carol", "alice@example.com", awaiting)
            .await
            .expect("answered"),
        Outcome::AddressTaken
    );
    let alice = find(&world, "alice").await.expect("alice");
    assert_eq!(
        alice.registration_expires_at(),
        Some(at(T0 + 3600)),
        "alice keeps hers"
    );
    let bobby = find(&world, "bobby").await.expect("bobby");
    assert_eq!(
        bobby.registration_expires_at(),
        Some(at(T0 + 10 + 7200)),
        "the new window"
    );

    // Past the old window from the second registrations: only alice's ended.
    world.clock.set(at(T0 + 10 + 3600));
    let removed = flows
        .delete_unactivated(super::unactivated::limit())
        .await
        .expect("upkeep");
    assert_eq!((removed.accounts, removed.holds), (1, 0), "{removed:?}");
    assert!(find(&world, "alice").await.is_none(), "alice removed");
    assert!(find(&world, "bobby").await.is_some(), "bobby's window runs");
    assert_eq!(
        register_with(&world, &flows, "carol", "carol@example.com", awaiting)
            .await
            .expect("answered"),
        Outcome::UsernameTaken,
        "carol's hold has the new window too"
    );

    world.clock.set(at(T0 + 10 + 7200));
    let removed = flows
        .delete_unactivated(super::unactivated::limit())
        .await
        .expect("upkeep");
    assert_eq!((removed.accounts, removed.holds), (1, 1), "{removed:?}");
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
        register_as(
            &world,
            &flows,
            "alice",
            "alice@example.com",
            Product::Commits
        )
        .await
        .expect("registered"),
        Answer::CheckYourMail
    );
    let alice = find(&world, "alice").await.expect("the account committed");
    assert_eq!(alice.standing().as_str(), "awaiting_activation");
    assert!(world.mails().await.is_empty(), "the mail was lost");
    deliver(&world, &[(MailFlow::Activation, "alice")]).await;
    assert_eq!(
        mails_of(&world, MailFlow::Activation, "alice@example.com").await,
        1,
        "the resend mails the link"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// With no worker running, queueing the registration's mail answers `WorkerStopped` instead of
/// reporting a queued mail: the account still committed, and the resend recovers it.
pub(super) async fn a_refused_registration_mail_is_reported(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let (flows, _not_running) = world.flows();
    let username = UsernamePolicy::ASCII_4_TO_16
        .parse("alice")
        .expect("username");
    let email = NormalizedEmail::parse("alice@example.com").expect("address");
    let hash: PasswordHash = hasher().hash_password(PASSWORD).await.expect("hash");
    let new = NewRegistration {
        username: &username,
        email: &email,
        password: &aster_forge_auth::accounts::test_support::new_password_hash(hash),
        standing: NewStanding::AwaitingActivation,
        request: &REQUEST,
    };
    let mail = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok::<_, FlowError<HookFailed>>(match flows.register_in(auth, new).await? {
            Registration::Created {
                then: AfterRegistration::Activation(mail),
                ..
            } => mail,
            other => panic!("awaiting activation: an activation mail, not {other:?}"),
        })
    })
    .await
    .expect("registered");
    assert_eq!(
        flows.queue_registration_mail(mail, "register"),
        Err(RequestRefused::WorkerStopped),
        "the refusal is reported"
    );
    assert!(
        find(&world, "alice").await.is_some(),
        "the account committed anyway"
    );
    assert_eq!(world.mails().await, []);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The probe "register (name, an address), then the name again" answers alike through the flows
/// whether the address was free or taken: "check your mail", then "username taken" (design §5.1,
/// 47 2026-12-09); the taken address's owner gets a notice, and no account is made. The hold's
/// expiry and upkeep are the store's (`tests/accounts/holds.rs`).
pub(super) async fn a_taken_address_answers_as_a_free_one(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    assert_eq!(
        answer(&world, "carol", "carol@example.com").await,
        Answer::CheckYourMail
    );
    assert_eq!(
        answer(&world, "carol", "carol2@example.com").await,
        Answer::UsernameTaken
    );
    assert_eq!(
        answer(&world, "bobby", "alice@example.com").await,
        Answer::CheckYourMail
    );
    assert!(find(&world, "bobby").await.is_none(), "no account");
    assert_eq!(
        mails_of(&world, MailFlow::AddressTaken, "alice@example.com").await,
        1,
        "the owner is told"
    );
    assert_eq!(
        answer(&world, "bobby", "bobby@example.com").await,
        Answer::UsernameTaken,
        "the flows hold the name"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Registering with a taken address queues a notice to its owner, within the owner's notice
/// allowance (one an hour): a flood mails one notice, and it never uses up the owner's own
/// activation mail. The flood comes after the registration link expired, so the owner's resend
/// needs a new link: had the notices taken the account's activation slots (one new link an
/// hour), it would be refused. Alice's registration window is moved a day out, so the resend
/// comes before it ends.
pub(super) async fn taken_address_notices_have_their_own_allowance(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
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
                 WHERE username = 'alice'"
            ),
            [at(T0 + 86_400).into()],
        ))
        .await
        .expect("a window of a day");
    let registered_mails = world.mails().await.len();
    for minute in 0..5 {
        world.clock.set(at(T0 + 3600 + 60 * minute));
        assert_eq!(
            answer(&world, &format!("probe{minute}"), "alice@example.com").await,
            Answer::CheckYourMail
        );
    }
    assert_eq!(
        mails_of(&world, MailFlow::AddressTaken, "alice@example.com").await,
        1,
        "a flood mails one notice an hour"
    );
    assert_eq!(world.mails().await.len(), registered_mails + 1);
    let alice = find(&world, "alice").await.expect("alice").id();
    assert_eq!(
        world
            .audits()
            .await
            .into_iter()
            .filter(
                |(event, account, context)| *event == AccountEvent::AddressTakenNoticed
                    && *account == alice
                    && context == "register"
            )
            .count(),
        1,
        "the notice is audited, for the owner's account, with the registration's context"
    );
    deliver(&world, &[(MailFlow::Activation, "alice")]).await;
    assert_eq!(
        mails_of(&world, MailFlow::Activation, "alice@example.com").await,
        2,
        "the owner's activation resend still goes: the notices took none of it"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
