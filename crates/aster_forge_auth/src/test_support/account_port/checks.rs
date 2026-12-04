//! The checks every backend runs.

use aster_forge_validation::login::LoginIdentifier;

use super::{
    AccountPortFixture, PortError, RawAccountValue, Spec, Suite, SuiteError, T0, address, at,
    fresh_email,
};
use crate::stage;
use crate::{
    Account, AccountId, AccountKey, AccountPort, AccountPublicId, AccountStatus, AuthTxn, Created,
    CredentialAccount, EmailChange, EmailVerification, FixedClock, Locked, NewAccount,
    PasswordChange, SessionVersion,
};

impl<F: AccountPortFixture> Suite<'_, F> {
    /// Locks `id` in a new transaction and runs `write` on the witness; commits on `Ok`.
    async fn write<T>(
        &self,
        id: AccountId,
        write: impl for<'t, 'a> AsyncFnOnce(&'a AuthTxn<'t, stage::Account>) -> Result<T, PortError<F>>,
    ) -> Result<T, SuiteError<PortError<F>>> {
        self.txn(async |auth| {
            let Locked::Locked { auth, account } = self
                .port()
                .lock(auth, AccountKey::Id(id))
                .await
                .map_err(SuiteError::Port)?
            else {
                panic!("lock(Id) must find account {id}");
            };
            assert_eq!(auth.account(), id, "lock must hold the account it found");
            assert_eq!(
                account.id, id,
                "lock must read the account it was asked for"
            );
            write(&auth).await.map_err(SuiteError::Port)
        })
        .await
    }

    /// The account's login lookup by `identifier`.
    async fn find_login(&self, identifier: &LoginIdentifier) -> Option<crate::LoginAccount> {
        self.port()
            .find_login_in(self.db(), identifier)
            .await
            .expect("find_login_in a canonical account")
    }
}

fn keys(account: &Account) -> [AccountKey<'_>; 4] {
    [
        AccountKey::Id(account.id),
        AccountKey::PublicId(account.public_id),
        AccountKey::Username(&account.username),
        AccountKey::Email(&account.email),
    ]
}

/// A new account has the documented initial state, and every key finds and locks it.
pub(super) async fn created_accounts_are_found_by_every_key<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
) {
    let hash = suite.hash("first password").await;
    let account = suite
        .create(Spec {
            password: Some(&hash),
            ..Spec::default()
        })
        .await;
    assert_eq!(account.email_verified_at, None, "unverified at creation");
    assert_eq!(
        account.pending_email, None,
        "no pending address at creation"
    );
    assert_eq!(account.status, AccountStatus::Active);
    assert!(!account.must_change_password);
    assert_eq!(
        account.session_version,
        SessionVersion::new(1),
        "the session version starts at 1"
    );
    assert!(account.has_password);
    assert_eq!(
        account.created_at,
        at(T0),
        "created_at is the clock's reading"
    );
    assert_eq!(
        account.updated_at,
        at(T0),
        "updated_at is the clock's reading"
    );

    for key in keys(&account) {
        assert_eq!(
            suite.find(key).await.as_ref(),
            Some(&account),
            "find_in({key:?}) must return the created account"
        );
        let (holder, found) = suite
            .txn(async |auth| {
                match suite
                    .port()
                    .lock(auth, key)
                    .await
                    .map_err(SuiteError::Port)?
                {
                    Locked::Locked { auth, account } => Ok((auth.account(), account)),
                    Locked::NotFound(_) => panic!("lock({key:?}) must find the created account"),
                }
            })
            .await
            .expect("lock");
        assert_eq!(
            holder, account.id,
            "lock({key:?}) must hold the account it read"
        );
        assert_eq!(
            found, account,
            "lock({key:?}) must read the created account"
        );
    }

    let disabled = suite
        .create(Spec {
            email_verified: true,
            must_change_password: true,
            disabled: true,
            ..Spec::default()
        })
        .await;
    assert_eq!(
        disabled.email_verified_at,
        Some(at(T0)),
        "a verified address is verified at the clock's reading"
    );
    assert!(disabled.must_change_password);
    assert_eq!(disabled.status, AccountStatus::Disabled);
    assert!(
        !disabled.has_password,
        "an account created without a password has none"
    );
    assert_eq!(suite.get(disabled.id).await, disabled);
}

/// Unknown keys find nothing, and `lock` gives the witness back at `Open`: the same
/// transaction goes on and creates an account.
pub(super) async fn unknown_keys_find_nothing<F: AccountPortFixture>(suite: &Suite<'_, F>) {
    let unknown_username = suite.username();
    let unknown_email = fresh_email();
    for key in [
        AccountKey::Id(AccountId::new(i64::MAX)),
        AccountKey::PublicId(AccountPublicId::generate()),
        AccountKey::Username(&unknown_username),
        AccountKey::Email(&unknown_email),
    ] {
        assert_eq!(
            suite.find(key).await,
            None,
            "find_in({key:?}) must find nothing"
        );
        // The witness comes back at `Open`: the same transaction goes on and creates an account.
        let created = suite
            .txn(async |auth| {
                let Locked::NotFound(auth) = suite
                    .port()
                    .lock(auth, key)
                    .await
                    .map_err(SuiteError::Port)?
                else {
                    panic!("lock({key:?}) must find nothing");
                };
                let (username, email) = (suite.username(), fresh_email());
                match suite
                    .port()
                    .create(auth, new_account(&username, &email), &FixedClock::new(T0))
                    .await
                    .map_err(SuiteError::Port)?
                {
                    Created::Created { account, .. } => Ok(account),
                    other => panic!("a create after NotFound must succeed, got {other:?}"),
                }
            })
            .await
            .expect("lock and create");
        assert_eq!(suite.get(created.id).await, created);
    }
}

fn new_account<'a>(
    username: &'a aster_forge_validation::username::Username,
    email: &'a aster_forge_validation::email::NormalizedEmail,
) -> NewAccount<'a> {
    NewAccount {
        username,
        email,
        email_verified: false,
        password: None,
        must_change_password: false,
        status: AccountStatus::Active,
    }
}

/// A taken username or address writes nothing, the username is reported first, and the
/// transaction stays usable: a later create in it commits.
pub(super) async fn create_reports_the_taken_key_username_first<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
) {
    let holder = suite.create(Spec::default()).await;
    let (free_username, free_email) = (suite.username(), fresh_email());
    let (last_username, last_email) = (suite.username(), fresh_email());
    let clock = FixedClock::new(T0);
    let created = suite
        .txn(async |auth| {
            let port = suite.port();
            let auth = match port
                .create(auth, new_account(&holder.username, &free_email), &clock)
                .await
                .map_err(SuiteError::Port)?
            {
                Created::UsernameTaken(auth) => auth,
                other => panic!("a taken username is UsernameTaken, got {other:?}"),
            };
            let auth = match port
                .create(auth, new_account(&free_username, &holder.email), &clock)
                .await
                .map_err(SuiteError::Port)?
            {
                Created::EmailTaken(auth) => auth,
                other => panic!("a taken address is EmailTaken, got {other:?}"),
            };
            let auth = match port
                .create(auth, new_account(&holder.username, &holder.email), &clock)
                .await
                .map_err(SuiteError::Port)?
            {
                Created::UsernameTaken(auth) => auth,
                other => panic!("the username is checked before the address, got {other:?}"),
            };
            match port
                .create(auth, new_account(&last_username, &last_email), &clock)
                .await
                .map_err(SuiteError::Port)?
            {
                Created::Created { account, .. } => Ok(account),
                other => panic!("a create after conflicts must succeed, got {other:?}"),
            }
        })
        .await
        .expect("the transaction stays usable after a conflict and commits");
    assert_eq!(suite.get(created.id).await, created);
    assert_eq!(
        suite.get(holder.id).await,
        holder,
        "a conflict writes nothing"
    );
    assert_eq!(suite.find(AccountKey::Username(&free_username)).await, None);
    assert_eq!(suite.find(AccountKey::Email(&free_email)).await, None);
}

/// Addresses that a case- or accent-insensitive collation would merge are different accounts.
pub(super) async fn keys_are_byte_exact<F: AccountPortFixture>(suite: &Suite<'_, F>) {
    let stem = uuid::Uuid::new_v4().simple().to_string();
    let spellings = [
        format!("{stem}-jose@example.com"),
        format!("{stem}-jos\u{e9}@example.com"),
        format!("{stem}-jos\u{c9}@example.com"),
        format!("{stem}-strasse@example.com"),
        format!("{stem}-stra\u{df}e@example.com"),
    ];
    let mut accounts = Vec::new();
    for spelling in &spellings {
        let email = address(spelling);
        accounts.push(
            suite
                .create(Spec {
                    email: Some(&email),
                    ..Spec::default()
                })
                .await,
        );
    }
    for account in &accounts {
        assert_eq!(
            suite.find(AccountKey::Email(&account.email)).await.as_ref(),
            Some(account),
            "an address must find exactly its own account (byte-exact comparison)"
        );
    }
}

/// A pending address matches no lookup and reserves nothing; setting it changes nothing else.
pub(super) async fn pending_addresses_match_no_lookup<F: AccountPortFixture>(suite: &Suite<'_, F>) {
    let account = suite.create(Spec::default()).await;
    let pending = fresh_email();
    suite
        .write(account.id, async |auth| {
            suite
                .port()
                .set_pending_email(auth, Some(&pending), &FixedClock::new(T0 + 1))
                .await
        })
        .await
        .expect("set the pending address");
    let stored = suite.get(account.id).await;
    assert_eq!(stored.pending_email.as_ref(), Some(&pending));
    assert_eq!(stored.updated_at, at(T0 + 1));
    assert_eq!(
        Account {
            pending_email: None,
            updated_at: account.updated_at,
            ..stored.clone()
        },
        account,
        "set_pending_email changes nothing else"
    );

    assert_eq!(
        suite.find(AccountKey::Email(&pending)).await,
        None,
        "find_in(Email) must not match a pending address"
    );
    assert!(
        suite
            .find_login(&LoginIdentifier::Email(pending.clone()))
            .await
            .is_none(),
        "find_login_in must not match a pending address"
    );
    let claimant = suite
        .txn(async |auth| {
            let Locked::NotFound(auth) = suite
                .port()
                .lock(auth, AccountKey::Email(&pending))
                .await
                .map_err(SuiteError::Port)?
            else {
                panic!("lock(Email) must not match a pending address");
            };
            let username = suite.username();
            match suite
                .port()
                .create(auth, new_account(&username, &pending), &FixedClock::new(T0))
                .await
                .map_err(SuiteError::Port)?
            {
                Created::Created { account, .. } => Ok(account),
                other => panic!("a pending address reserves nothing, got {other:?}"),
            }
        })
        .await
        .expect("claim the pending address");
    assert_eq!(claimant.email, pending);
    assert_eq!(
        suite.get(account.id).await,
        stored,
        "the claim leaves the pending change alone"
    );

    suite
        .write(account.id, async |auth| {
            suite
                .port()
                .set_pending_email(auth, None, &FixedClock::new(T0 + 2))
                .await
        })
        .await
        .expect("clear the pending address");
    let cleared = suite.get(account.id).await;
    assert_eq!(cleared.pending_email, None);
    assert_eq!(cleared.updated_at, at(T0 + 2));
    suite
        .write(account.id, async |auth| {
            suite
                .port()
                .set_pending_email(auth, None, &FixedClock::new(T0 + 3))
                .await
        })
        .await
        .expect("clear it again");
    assert_eq!(
        suite.get(account.id).await,
        cleared,
        "a write that changes nothing writes nothing"
    );
}

/// `Chosen` and `Temporary` bump the session version and set `must_change_password`;
/// `Rehash` changes only the hash.
pub(super) async fn password_changes_follow_the_session_version_rule<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
) {
    let account = suite.create(Spec::default()).await;
    let login = LoginIdentifier::Username(account.username.clone());
    let steps = [
        (PasswordChange::Temporary, 2, true),
        (PasswordChange::Rehash, 2, true),
        (PasswordChange::Chosen, 3, false),
        (PasswordChange::Rehash, 3, false),
        (PasswordChange::Chosen, 4, false),
    ];
    let mut now = T0;
    for (change, version, must_change) in steps {
        now += 1;
        let hash = suite.hash(&format!("password at {now}")).await;
        let returned = suite
            .write(account.id, async |auth| {
                suite
                    .port()
                    .set_password(auth, &hash, change, &FixedClock::new(now))
                    .await
            })
            .await
            .expect("set_password");
        let stored = suite.get(account.id).await;
        assert_eq!(
            returned, stored.session_version,
            "set_password({change:?}) returns the stored session version"
        );
        assert_eq!(
            stored.session_version,
            SessionVersion::new(version),
            "set_password({change:?}) and the session version"
        );
        assert_eq!(
            stored.must_change_password, must_change,
            "set_password({change:?}) and must_change_password"
        );
        assert!(stored.has_password);
        assert_eq!(stored.updated_at, at(now));
        assert_eq!(
            Account {
                session_version: account.session_version,
                must_change_password: account.must_change_password,
                has_password: account.has_password,
                updated_at: account.updated_at,
                ..stored.clone()
            },
            account,
            "set_password({change:?}) changes nothing else"
        );
        let found = suite.find_login(&login).await.expect("find_login_in");
        assert_eq!(
            found.password_hash(),
            Some(hash.as_str()),
            "set_password({change:?}) stores the hash"
        );
        if change == PasswordChange::Rehash {
            let again = suite
                .write(account.id, async |auth| {
                    suite
                        .port()
                        .set_password(auth, &hash, change, &FixedClock::new(now + 100))
                        .await
                })
                .await
                .expect("rehash to the stored hash");
            assert_eq!(again, stored.session_version);
            assert_eq!(
                suite.get(account.id).await,
                stored,
                "a rehash to the stored hash changes nothing, so writes nothing"
            );
        }
    }
}

/// `set_status` bumps the session version only when the status changes.
pub(super) async fn status_changes_bump_only_on_change<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
) {
    let account = suite.create(Spec::default()).await;
    let steps = [
        (AccountStatus::Disabled, 2, T0 + 1),
        (AccountStatus::Disabled, 2, T0 + 1),
        (AccountStatus::Active, 3, T0 + 3),
        (AccountStatus::Active, 3, T0 + 3),
    ];
    let mut now = T0;
    for (status, version, updated_at) in steps {
        now += 1;
        let returned = suite
            .write(account.id, async |auth| {
                suite
                    .port()
                    .set_status(auth, status, &FixedClock::new(now))
                    .await
            })
            .await
            .expect("set_status");
        let stored = suite.get(account.id).await;
        assert_eq!(stored.status, status);
        assert_eq!(
            (returned, stored.session_version),
            (SessionVersion::new(version), SessionVersion::new(version)),
            "set_status({status:?}) at {now}: the session version bumps only on a change"
        );
        assert_eq!(
            stored.updated_at,
            at(updated_at),
            "set_status({status:?}) at {now}: a write that changes nothing writes nothing"
        );
    }
}

/// Verifying sets `email_verified_at` once; unverifying clears it and bumps the session version,
/// only when it was verified.
pub(super) async fn verification_changes_bump_only_when_unverifying<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
) {
    let account = suite.create(Spec::default()).await;
    let steps = [
        (EmailVerification::Verified, 1, Some(T0 + 1), T0 + 1),
        (EmailVerification::Verified, 1, Some(T0 + 1), T0 + 1),
        (EmailVerification::Unverified, 2, None, T0 + 3),
        (EmailVerification::Unverified, 2, None, T0 + 3),
    ];
    let mut now = T0;
    for (verification, version, verified_at, updated_at) in steps {
        now += 1;
        let returned = suite
            .write(account.id, async |auth| {
                suite
                    .port()
                    .set_email_verification(auth, verification, &FixedClock::new(now))
                    .await
            })
            .await
            .expect("set_email_verification");
        let stored = suite.get(account.id).await;
        assert_eq!(
            stored.email_verified_at,
            verified_at.map(at),
            "set_email_verification({verification:?}) at {now}"
        );
        assert_eq!(
            (returned, stored.session_version),
            (SessionVersion::new(version), SessionVersion::new(version)),
            "set_email_verification({verification:?}) at {now}: only unverifying bumps"
        );
        assert_eq!(
            stored.updated_at,
            at(updated_at),
            "set_email_verification({verification:?}) at {now}: no change, no write"
        );
    }
}

/// `bump_session_version` adds one; at `i64::MAX` every bumping write fails and writes nothing.
pub(super) async fn session_versions_never_wrap<F: AccountPortFixture>(suite: &Suite<'_, F>) {
    let account = suite
        .create(Spec {
            email_verified: true,
            ..Spec::default()
        })
        .await;
    let returned = suite
        .write(account.id, async |auth| {
            suite
                .port()
                .bump_session_version(auth, &FixedClock::new(T0 + 1))
                .await
        })
        .await
        .expect("bump_session_version");
    let stored = suite.get(account.id).await;
    assert_eq!(returned, SessionVersion::new(2));
    assert_eq!(stored.session_version, SessionVersion::new(2));
    assert_eq!(stored.updated_at, at(T0 + 1));

    suite
        .fixture
        .write_raw(account.id, RawAccountValue::SessionVersion(i64::MAX))
        .await;
    let exhausted = suite.get(account.id).await;
    let max = SessionVersion::new(i64::MAX.unsigned_abs());
    assert_eq!(
        exhausted.session_version, max,
        "i64::MAX is a stored version"
    );
    let hash = suite.hash("exhausted").await;
    let clock = FixedClock::new(T0 + 2);
    let port = suite.port();
    let attempts = [
        (
            "bump_session_version",
            suite
                .write(account.id, async |auth| {
                    port.bump_session_version(auth, &clock).await
                })
                .await,
        ),
        (
            "set_password(Chosen)",
            suite
                .write(account.id, async |auth| {
                    port.set_password(auth, &hash, PasswordChange::Chosen, &clock)
                        .await
                })
                .await,
        ),
        (
            "set_status(Disabled)",
            suite
                .write(account.id, async |auth| {
                    port.set_status(auth, AccountStatus::Disabled, &clock).await
                })
                .await,
        ),
        (
            "set_email_verification(Unverified)",
            suite
                .write(account.id, async |auth| {
                    port.set_email_verification(auth, EmailVerification::Unverified, &clock)
                        .await
                })
                .await,
        ),
    ];
    for (write, result) in attempts {
        match result {
            Err(SuiteError::Port(_)) => {}
            other => panic!("{write} at i64::MAX must be the port's error, got {other:?}"),
        }
        assert_eq!(
            suite.get(account.id).await,
            exhausted,
            "{write} at i64::MAX writes nothing"
        );
    }
    let rehashed = suite
        .write(account.id, async |auth| {
            port.set_password(auth, &hash, PasswordChange::Rehash, &clock)
                .await
        })
        .await
        .expect("a rehash bumps nothing, so it still works");
    assert_eq!(rehashed, max);
}

/// `set_email` outcomes: `Taken` writes nothing and leaves the transaction usable, `Changed`
/// clears the pending address and applies the verification without bumping, `Unchanged`
/// writes nothing, and the old address is free afterwards.
pub(super) async fn email_changes<F: AccountPortFixture>(suite: &Suite<'_, F>) {
    let account = suite
        .create(Spec {
            email_verified: true,
            ..Spec::default()
        })
        .await;
    let other = suite.create(Spec::default()).await;
    let port = suite.port();

    let pending = fresh_email();
    let outcome = suite
        .write(account.id, async |auth| {
            port.set_pending_email(auth, Some(&pending), &FixedClock::new(T0 + 1))
                .await?;
            let outcome = port
                .set_email(
                    auth,
                    &other.email,
                    EmailVerification::Verified,
                    &FixedClock::new(T0 + 1),
                )
                .await?;
            // The transaction goes on after `Taken`, and commits.
            port.set_status(auth, AccountStatus::Disabled, &FixedClock::new(T0 + 1))
                .await?;
            Ok(outcome)
        })
        .await
        .expect("the transaction stays usable after Taken and commits");
    assert_eq!(
        outcome,
        EmailChange::Taken,
        "another account's address is taken"
    );
    let stored = suite.get(account.id).await;
    assert_eq!(stored.email, account.email, "Taken writes nothing");
    assert_eq!(
        stored.pending_email.as_ref(),
        Some(&pending),
        "Taken writes nothing"
    );
    assert_eq!(stored.email_verified_at, account.email_verified_at);
    assert_eq!(
        stored.status,
        AccountStatus::Disabled,
        "the write after Taken committed"
    );
    assert_eq!(suite.get(other.id).await, other);

    changes_and_the_old_address_frees(suite, &account, &stored).await;
}

/// The rest of [`email_changes`]: `Changed`, `Unchanged`, an unverified change, and the old
/// address free afterwards. `stored` holds `account` after the `Taken` attempt, with a pending
/// address.
async fn changes_and_the_old_address_frees<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
    account: &Account,
    stored: &Account,
) {
    let port = suite.port();
    let pending = stored
        .pending_email
        .clone()
        .expect("a pending address from the Taken attempt");
    let outcome = suite
        .write(account.id, async |auth| {
            port.set_email(
                auth,
                &pending,
                EmailVerification::Verified,
                &FixedClock::new(T0 + 2),
            )
            .await
        })
        .await
        .expect("set_email");
    assert_eq!(outcome, EmailChange::Changed);
    let changed = suite.get(account.id).await;
    assert_eq!(changed.email, pending);
    assert_eq!(
        changed.pending_email, None,
        "set_email clears the pending address"
    );
    assert_eq!(changed.email_verified_at, Some(at(T0 + 2)));
    assert_eq!(
        changed.session_version, stored.session_version,
        "an address change does not bump the session version"
    );
    assert_eq!(changed.updated_at, at(T0 + 2));
    assert_eq!(
        suite.find(AccountKey::Email(&pending)).await.as_ref(),
        Some(&changed)
    );
    assert_eq!(
        suite.find(AccountKey::Email(&account.email)).await,
        None,
        "the old address finds nothing"
    );

    let outcome = suite
        .write(account.id, async |auth| {
            port.set_email(
                auth,
                &pending,
                EmailVerification::Unverified,
                &FixedClock::new(T0 + 3),
            )
            .await
        })
        .await
        .expect("set_email to the same address");
    assert_eq!(outcome, EmailChange::Unchanged);
    assert_eq!(
        suite.get(account.id).await,
        changed,
        "Unchanged writes nothing"
    );

    let next = fresh_email();
    let outcome = suite
        .write(account.id, async |auth| {
            port.set_email(
                auth,
                &next,
                EmailVerification::Unverified,
                &FixedClock::new(T0 + 4),
            )
            .await
        })
        .await
        .expect("set_email unverified");
    assert_eq!(outcome, EmailChange::Changed);
    let unverified = suite.get(account.id).await;
    assert_eq!(unverified.email, next);
    assert_eq!(unverified.email_verified_at, None);
    assert_eq!(unverified.session_version, stored.session_version);

    let reused = suite
        .create(Spec {
            email: Some(&account.email),
            ..Spec::default()
        })
        .await;
    assert_eq!(
        reused.email, account.email,
        "the previous address is free again"
    );
}

/// The login lookup returns the account, the matched column as its login key, and the stored
/// hash.
pub(super) async fn login_lookups_return_the_matched_key_and_hash<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
) {
    let hash = suite.hash("login").await;
    let account = suite
        .create(Spec {
            password: Some(&hash),
            ..Spec::default()
        })
        .await;
    let by_username = suite
        .find_login(&LoginIdentifier::Username(account.username.clone()))
        .await
        .expect("find_login_in(Username)");
    assert_eq!(by_username.account(), &account);
    assert_eq!(by_username.login_key(), account.username.as_str());
    assert_eq!(by_username.password_hash(), Some(hash.as_str()));
    let by_email = suite
        .find_login(&LoginIdentifier::Email(account.email.clone()))
        .await
        .expect("find_login_in(Email)");
    assert_eq!(by_email.account(), &account);
    assert_eq!(by_email.login_key(), account.email.as_str());
    assert_eq!(by_email.password_hash(), Some(hash.as_str()));

    let without = suite.create(Spec::default()).await;
    let found = suite
        .find_login(&LoginIdentifier::Username(without.username.clone()))
        .await
        .expect("find_login_in without a password");
    assert_eq!(found.password_hash(), None);
    assert!(!found.account().has_password);

    assert!(
        suite
            .find_login(&LoginIdentifier::Username(suite.username()))
            .await
            .is_none()
    );
    assert!(
        suite
            .find_login(&LoginIdentifier::Email(fresh_email()))
            .await
            .is_none()
    );
}

/// `delete` removes the locked account only, and frees its username and address.
pub(super) async fn delete_removes_only_the_locked_account<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
) {
    let account = suite.create(Spec::default()).await;
    let other = suite.create(Spec::default()).await;
    suite
        .txn(async |auth| {
            let Locked::Locked { auth, .. } = suite
                .port()
                .lock(auth, AccountKey::Id(account.id))
                .await
                .map_err(SuiteError::Port)?
            else {
                panic!("lock(Id) must find the account");
            };
            suite.port().delete(auth).await.map_err(SuiteError::Port)
        })
        .await
        .expect("delete");
    for key in keys(&account) {
        assert_eq!(
            suite.find(key).await,
            None,
            "a deleted account is gone ({key:?})"
        );
    }
    assert_eq!(
        suite.get(other.id).await,
        other,
        "delete touches one account"
    );
    let again = suite
        .create(Spec {
            username: Some(&account.username),
            email: Some(&account.email),
            ..Spec::default()
        })
        .await;
    assert_ne!(again.id, account.id);
    assert_ne!(again.public_id, account.public_id);
}

/// A non-canonical stored value is the port's error from every read, never an `Account`.
pub(super) async fn non_canonical_values_fail_closed<F: AccountPortFixture>(suite: &Suite<'_, F>) {
    let stem = uuid::Uuid::new_v4().simple().to_string();
    let username = suite.username().as_str().to_ascii_uppercase();
    let email = format!("{stem}@EXAMPLE.com");
    let pending = format!("Pending-{stem}@example.com");
    // A version 1 UUID: valid, but not a v4 public id.
    let mut bytes = *uuid::Uuid::new_v4().as_bytes();
    bytes[6] = (bytes[6] & 0x0f) | 0x10;
    let not_v4 = uuid::Uuid::from_bytes(bytes);
    let values = [
        RawAccountValue::Username(&username),
        RawAccountValue::Email(&email),
        RawAccountValue::PendingEmail(&pending),
        RawAccountValue::PublicId(not_v4),
        RawAccountValue::SessionVersion(-1),
    ];
    for value in values {
        let account = suite.create(Spec::default()).await;
        suite.fixture.write_raw(account.id, value).await;
        assert!(
            suite
                .port()
                .find_in(suite.db(), AccountKey::Id(account.id))
                .await
                .is_err(),
            "find_in must refuse a stored {value:?}"
        );
        let locked = suite
            .txn(async |auth| {
                suite
                    .port()
                    .lock(auth, AccountKey::Id(account.id))
                    .await
                    .map(|_| ())
                    .map_err(SuiteError::Port)
            })
            .await;
        assert!(
            matches!(locked, Err(SuiteError::Port(_))),
            "lock must refuse a stored {value:?}"
        );
        let identifier = if matches!(value, RawAccountValue::Username(_)) {
            LoginIdentifier::Email(account.email.clone())
        } else {
            LoginIdentifier::Username(account.username.clone())
        };
        assert!(
            suite
                .port()
                .find_login_in(suite.db(), &identifier)
                .await
                .is_err(),
            "find_login_in must refuse a stored {value:?}"
        );
    }
}
