//! The [`AccountPort`] conformance suite.
//!
//! A product runs [`check_account_port`] against its own port, on `SQLite`, `PostgreSQL` and
//! `MySQL` as it supports them, from a dev-dependency on `aster_forge_auth` with
//! `test-support`. Forge runs it against its reference port (`tests/account_port.rs`, a fixture
//! product table). It checks, on the port's own table:
//!
//! - **Create and find**: a new account has the documented initial state; every
//!   [`AccountKey`] finds and locks it; unknown keys find nothing and give the witness back at
//!   `Open`.
//! - **Conflicts**: a taken username or address writes nothing, is reported username first, and
//!   leaves the transaction usable (the `PostgreSQL` aborted-transaction trap).
//! - **Byte-exact keys**: addresses that differ only by accent or the case of a non-ASCII letter
//!   are different accounts (a case- or accent-insensitive `MySQL` collation fails this).
//! - **Pending addresses** match no lookup and reserve nothing.
//! - **Writes**: the session-version rule of every write, `must_change_password`, verification
//!   and status changes, `updated_at` taken from the clock passed to the write and kept when
//!   nothing changes, no wrap past `i64::MAX`, `EmailChange` outcomes, deletion, and no write
//!   touching another account.
//! - **Login lookups**: the login key is the matched column, and the stored hash comes back.
//! - **Fail closed**: a non-canonical stored username, address, pending address, public id or
//!   session version is the port's error, from every read.
//! - **Lock waits** (`PostgreSQL` and `MySQL`, where another transaction's wait is observable):
//!   `lock` by every key waits for a transaction holding the row, and a write after the wait
//!   reads the clock after it; a create that conflicts with an uncommitted one waits for it and
//!   then reports the taken username with the transaction still usable; an address claimed by
//!   an uncommitted change is never `Changed` for a second account; a write computes from the
//!   current row even after the transaction read an older snapshot. On `SQLite` the writer
//!   transaction serializes, so there is no wait to observe.
//!
//! The suite creates its own accounts with random usernames and addresses, so it can share a
//! database with other data; the lock-wait checks read the server's lock-wait views for the whole
//! database, so nothing else may wait on a lock in it meanwhile. It panics on the first broken
//! rule, like an assertion.
#![cfg_attr(
    not(test),
    expect(
        clippy::panic,
        clippy::expect_used,
        reason = "test support: a broken rule is a test failure"
    )
)]

mod checks;
mod lock_wait;

use std::future::Future;

use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::DbError;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::username::{Username, UsernamePolicy};
use chrono::{DateTime, Utc};
use sea_orm::{DatabaseBackend, DatabaseConnection};
use uuid::Uuid;

use crate::stage::{NoAccount, Open};
use crate::{
    Account, AccountId, AccountKey, AccountPort, AccountStatus, AuthTxn, Created, FixedClock,
    NewAccount, PasswordHash, PasswordHashRuntime, with_auth_transaction,
};

/// What the suite needs from the product besides its port.
pub trait AccountPortFixture: Sync {
    /// The port under test.
    type Port: AccountPort;

    /// The port under test.
    fn port(&self) -> &Self::Port;

    /// The database the port's table is in, migrated. The suite runs its transactions here.
    fn db(&self) -> &DatabaseConnection;

    /// The product's username policy, the one the port parses stored usernames with. It must
    /// accept 12 lowercase ASCII letters and digits (or `max_len` of them, if fewer).
    fn usernames(&self) -> &UsernamePolicy;

    /// A new connection pool to the same database, for a transaction that has to wait on
    /// another one. Used on `PostgreSQL` and `MySQL` only; the suite closes it.
    fn connect(&self) -> impl Future<Output = DatabaseConnection> + Send;

    /// Writes `value` into `account`'s row as it is, past the port, the way a legacy or corrupt
    /// row would hold it.
    fn write_raw(
        &self,
        account: AccountId,
        value: RawAccountValue<'_>,
    ) -> impl Future<Output = ()> + Send;
}

/// A stored value the port must refuse to read ([`AccountPortFixture::write_raw`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RawAccountValue<'a> {
    /// The username column holds this text.
    Username(&'a str),
    /// The address column holds this text.
    Email(&'a str),
    /// The pending address column holds this text.
    PendingEmail(&'a str),
    /// The public id column holds this UUID, in the product's own encoding.
    PublicId(Uuid),
    /// The session version column holds this number.
    SessionVersion(i64),
}

/// Runs the whole suite against `fixture`'s port on its database. The lock-wait checks run on
/// `PostgreSQL` and `MySQL` only.
///
/// # Panics
///
/// On the first rule the port breaks, naming it; and when the database or the clock-free parts of
/// the fixture fail.
pub async fn check_account_port<F: AccountPortFixture>(fixture: &F) {
    let suite = Suite::new(fixture);
    let bystander = suite.create(Spec::default()).await;

    checks::created_accounts_are_found_by_every_key(&suite).await;
    checks::unknown_keys_find_nothing(&suite).await;
    checks::create_reports_the_taken_key_username_first(&suite).await;
    checks::keys_are_byte_exact(&suite).await;
    checks::pending_addresses_match_no_lookup(&suite).await;
    checks::password_changes_follow_the_session_version_rule(&suite).await;
    checks::status_changes_bump_only_on_change(&suite).await;
    checks::verification_changes_bump_only_when_unverifying(&suite).await;
    checks::session_versions_never_wrap(&suite).await;
    checks::email_changes(&suite).await;
    checks::login_lookups_return_the_matched_key_and_hash(&suite).await;
    checks::delete_removes_only_the_locked_account(&suite).await;
    checks::non_canonical_values_fail_closed(&suite).await;
    if matches!(
        fixture.db().get_database_backend(),
        DatabaseBackend::Postgres | DatabaseBackend::MySql
    ) {
        for key in lock_wait::KeyKind::ALL {
            lock_wait::lock_waits_and_the_write_reads_the_clock_after(&suite, key).await;
        }
        lock_wait::a_contended_create_reports_the_taken_username(&suite).await;
        lock_wait::a_contended_address_is_never_changed_twice(&suite).await;
        lock_wait::a_write_after_a_stale_snapshot_uses_the_current_row(&suite).await;
    }

    assert_eq!(
        suite.find(AccountKey::Id(bystander.id)).await.as_ref(),
        Some(&bystander),
        "writes must touch only the locked account"
    );
}

/// The port's error type.
type PortError<F> = <<F as AccountPortFixture>::Port as AccountPort>::Error;

/// The suite's transactions fail with the port's error or a begin or commit error.
#[derive(Debug, thiserror::Error)]
enum SuiteError<E> {
    #[error("the port failed")]
    Port(#[source] E),
    #[error("the transaction failed")]
    Database(#[from] DbError),
}

/// 2027-01-15T08:00:00Z: the suite's clocks start here.
const T0: i64 = 1_800_000_000;

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("a timestamp the suite chose")
}

/// The fixture, a cheap password hasher and the account factory.
struct Suite<'f, F> {
    fixture: &'f F,
    hasher: PasswordHashRuntime,
}

/// A new account's columns; the username and address are fresh unless set.
#[derive(Default)]
struct Spec<'a> {
    username: Option<&'a Username>,
    email: Option<&'a NormalizedEmail>,
    email_verified: bool,
    password: Option<&'a PasswordHash>,
    must_change_password: bool,
    disabled: bool,
}

impl<'f, F: AccountPortFixture> Suite<'f, F> {
    fn new(fixture: &'f F) -> Self {
        // The cheapest Argon2id parameters: the suite checks storage, not hashing.
        let policy = PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(8, 1, 1, 32).expect("work factor"),
            PasswordHashVerificationLimits::new(8, 1, 1, 32).expect("limits"),
        )
        .expect("policy");
        Self {
            fixture,
            hasher: PasswordHashRuntime::with_policy(2, policy).expect("hasher"),
        }
    }

    fn port(&self) -> &F::Port {
        self.fixture.port()
    }

    fn db(&self) -> &DatabaseConnection {
        self.fixture.db()
    }

    /// A username nobody has: random lowercase hex after a letter.
    fn username(&self) -> Username {
        let policy = self.fixture.usernames();
        let length = policy.max_len().min(12).max(policy.min_len());
        let random = Uuid::new_v4().simple().to_string();
        let candidate: String = std::iter::once('u')
            .chain(random.chars())
            .take(length)
            .collect();
        policy.parse(&candidate).unwrap_or_else(|error| {
            panic!("the username policy must accept {candidate:?} (see `usernames`): {error}")
        })
    }

    async fn hash(&self, password: &str) -> PasswordHash {
        self.hasher.hash_password(password).await.expect("hash")
    }

    /// Runs `operation` in one auth transaction on the fixture's database.
    async fn txn<T>(
        &self,
        operation: impl for<'t> AsyncFnOnce(
            AuthTxn<'t, Open, NoAccount>,
        ) -> Result<T, SuiteError<PortError<F>>>,
    ) -> Result<T, SuiteError<PortError<F>>> {
        with_auth_transaction(self.db(), operation).await
    }

    /// Creates and commits an account at `T0`.
    async fn create(&self, spec: Spec<'_>) -> Account {
        let username = spec.username.cloned().unwrap_or_else(|| self.username());
        let email = spec.email.cloned().unwrap_or_else(fresh_email);
        let new = NewAccount {
            username: &username,
            email: &email,
            email_verified: spec.email_verified,
            password: spec.password,
            must_change_password: spec.must_change_password,
            status: if spec.disabled {
                AccountStatus::Disabled
            } else {
                AccountStatus::Active
            },
        };
        self.txn(async |auth| {
            match self
                .port()
                .create(auth, new, &FixedClock::new(T0))
                .await
                .map_err(SuiteError::Port)?
            {
                Created::Created { account, .. } => Ok(account),
                other => panic!("a fresh username and address must be created, got {other:?}"),
            }
        })
        .await
        .expect("create a fresh account")
    }

    /// The account `key` names, read without a lock.
    async fn find(&self, key: AccountKey<'_>) -> Option<Account> {
        self.port()
            .find_in(self.db(), key)
            .await
            .expect("find_in a canonical account")
    }

    /// The account with `id`, which must exist.
    async fn get(&self, id: AccountId) -> Account {
        self.find(AccountKey::Id(id))
            .await
            .expect("the account still exists")
    }
}

/// An address nobody has.
fn fresh_email() -> NormalizedEmail {
    address(&format!("{}@example.com", Uuid::new_v4().simple()))
}

/// `text` as a normalized address.
fn address(text: &str) -> NormalizedEmail {
    NormalizedEmail::parse(text).expect("an address the suite chose")
}
