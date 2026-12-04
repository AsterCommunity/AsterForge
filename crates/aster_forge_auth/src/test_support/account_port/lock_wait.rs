//! The checks that need another transaction's lock wait to be observable: `PostgreSQL` and
//! `MySQL`, through their lock-wait views. On `SQLite` the writer transaction serializes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use tokio::sync::Notify;

use super::{AccountPortFixture, Spec, Suite, SuiteError, T0, at, fresh_email};
use crate::{
    Account, AccountKey, AccountPort, AccountStatus, AuthError, Clock, Created, EmailChange,
    EmailVerification, FixedClock, Locked, NewAccount, PasswordChange, with_auth_transaction,
};

/// The key a lock-wait check locks by.
#[derive(Clone, Copy, Debug)]
pub(super) enum KeyKind {
    Id,
    PublicId,
    Username,
    Email,
}

impl KeyKind {
    pub(super) const ALL: [Self; 4] = [Self::Id, Self::PublicId, Self::Username, Self::Email];

    fn of(self, account: &Account) -> AccountKey<'_> {
        match self {
            Self::Id => AccountKey::Id(account.id),
            Self::PublicId => AccountKey::PublicId(account.public_id),
            Self::Username => AccountKey::Username(&account.username),
            Self::Email => AccountKey::Email(&account.email),
        }
    }
}

/// Reads `before` while another transaction holds the lock and `after` once it let go, so the
/// time a write stores shows which side of the lock it read the clock on.
struct LockSidedClock {
    released: AtomicBool,
    before: i64,
    after: i64,
}

impl LockSidedClock {
    const fn new(before: i64) -> Self {
        Self {
            released: AtomicBool::new(false),
            before,
            after: before + 1,
        }
    }
}

impl Clock for LockSidedClock {
    fn now_unix_seconds(&self) -> Result<i64, AuthError> {
        Ok(if self.released.load(Ordering::SeqCst) {
            self.after
        } else {
            self.before
        })
    }
}

/// A holder transaction's signals: it holds its locks (`held`), and may commit (`release`).
#[derive(Default)]
struct Hold {
    held: Notify,
    release: Notify,
}

/// Returns once a transaction on the database waits for a lock, as the server's lock-wait view
/// shows. Panics when `finished` is set first (the waiter did not wait) or after 30 seconds.
async fn wait_until_blocked(db: &DatabaseConnection, finished: &AtomicBool, what: &str) {
    let backend = db.get_database_backend();
    let waiting = match backend {
        DatabaseBackend::Postgres => {
            "SELECT COUNT(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock'"
        }
        DatabaseBackend::MySql => {
            "SELECT COUNT(*) FROM performance_schema.data_lock_waits w \
             JOIN performance_schema.data_locks l \
             ON l.ENGINE_LOCK_ID = w.REQUESTING_ENGINE_LOCK_ID \
             WHERE l.OBJECT_SCHEMA = DATABASE()"
        }
        other => panic!("no lock-wait view on {other:?}"),
    };
    for _ in 0..3_000 {
        assert!(
            !finished.load(Ordering::SeqCst),
            "{what} finished while another transaction held the lock: it must wait"
        );
        let count: i64 = db
            .query_one_raw(Statement::from_string(backend, waiting))
            .await
            .expect("the lock-wait view")
            .expect("one row")
            .try_get_by_index(0)
            .expect("a count");
        if count > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} never waited for the lock another transaction held");
}

/// `lock` by `kind` waits while another transaction holds the account's row, and a write after
/// the wait reads the clock after it.
pub(super) async fn lock_waits_and_the_write_reads_the_clock_after<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
    kind: KeyKind,
) {
    let account = suite.create(Spec::default()).await;
    let key = kind.of(&account);
    let hash = suite.hash("after the wait").await;
    let (holder_db, waiter_db) = (suite.fixture.connect().await, suite.fixture.connect().await);
    let port = suite.port();
    let hold = Hold::default();
    let finished = AtomicBool::new(false);
    let clock = LockSidedClock::new(T0 + 100);

    let holder = async {
        with_auth_transaction(&holder_db, async |auth| {
            let Locked::Locked { auth: _held, .. } =
                port.lock(auth, key).await.map_err(SuiteError::Port)?
            else {
                panic!("lock({kind:?}) must find the account");
            };
            hold.held.notify_one();
            hold.release.notified().await;
            Ok::<_, SuiteError<_>>(())
        })
        .await
        .expect("the holder commits");
    };
    let waiter = async {
        hold.held.notified().await;
        let version = with_auth_transaction(&waiter_db, async |auth| {
            let Locked::Locked { auth, .. } =
                port.lock(auth, key).await.map_err(SuiteError::Port)?
            else {
                panic!("lock({kind:?}) must find the account");
            };
            port.set_password(&auth, &hash, PasswordChange::Chosen, &clock)
                .await
                .map_err(SuiteError::Port)
        })
        .await
        .expect("the waiter commits");
        finished.store(true, Ordering::SeqCst);
        version
    };
    let controller = async {
        wait_until_blocked(suite.db(), &finished, &format!("lock({kind:?})")).await;
        clock.released.store(true, Ordering::SeqCst);
        hold.release.notify_one();
    };
    let ((), version, ()) = tokio::join!(holder, waiter, controller);

    let stored = suite.get(account.id).await;
    assert_eq!(version, stored.session_version);
    assert_eq!(
        stored.session_version.value(),
        account.session_version.value() + 1,
        "the waiter's write applied once, after the holder's"
    );
    assert_eq!(
        stored.updated_at,
        at(clock.after),
        "a write after lock({kind:?}) waited reads the clock after the wait"
    );
    holder_db.close().await.expect("close");
    waiter_db.close().await.expect("close");
}

/// A create whose username an uncommitted create holds waits for it, then reports
/// `UsernameTaken` with the transaction still usable.
pub(super) async fn a_contended_create_reports_the_taken_username<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
) {
    let (username, first_email, second_email) = (suite.username(), fresh_email(), fresh_email());
    let (other_username, other_email) = (suite.username(), fresh_email());
    let new = |username, email| NewAccount {
        username,
        email,
        email_verified: false,
        password: None,
        must_change_password: false,
        status: AccountStatus::Active,
    };
    let (holder_db, waiter_db) = (suite.fixture.connect().await, suite.fixture.connect().await);
    let port = suite.port();
    let clock = FixedClock::new(T0);
    let hold = Hold::default();
    let finished = AtomicBool::new(false);

    let holder = async {
        with_auth_transaction(&holder_db, async |auth| {
            match port
                .create(auth, new(&username, &first_email), &clock)
                .await
                .map_err(SuiteError::Port)?
            {
                Created::Created { account, .. } => {
                    hold.held.notify_one();
                    hold.release.notified().await;
                    Ok::<_, SuiteError<_>>(account)
                }
                other => panic!("a fresh username and address must be created, got {other:?}"),
            }
        })
        .await
        .expect("the holder commits")
    };
    let waiter = async {
        hold.held.notified().await;
        let account = with_auth_transaction(&waiter_db, async |auth| {
            let auth = match port
                .create(auth, new(&username, &second_email), &clock)
                .await
                .map_err(SuiteError::Port)?
            {
                Created::UsernameTaken(auth) => auth,
                other => panic!(
                    "a username an uncommitted create holds is UsernameTaken once it commits, \
                     got {other:?}"
                ),
            };
            match port
                .create(auth, new(&other_username, &other_email), &clock)
                .await
                .map_err(SuiteError::Port)?
            {
                Created::Created { account, .. } => Ok::<_, SuiteError<_>>(account),
                other => panic!("a create after a contended conflict must succeed, got {other:?}"),
            }
        })
        .await
        .expect("the waiter's transaction stays usable and commits");
        finished.store(true, Ordering::SeqCst);
        account
    };
    let controller = async {
        wait_until_blocked(suite.db(), &finished, "a contended create").await;
        hold.release.notify_one();
    };
    let (first, second, ()) = tokio::join!(holder, waiter, controller);

    assert_eq!(
        suite.find(AccountKey::Username(&username)).await.as_ref(),
        Some(&first)
    );
    assert_eq!(suite.get(second.id).await, second);
    assert_eq!(
        suite.find(AccountKey::Email(&second_email)).await,
        None,
        "the refused create wrote nothing"
    );
    holder_db.close().await.expect("close");
    waiter_db.close().await.expect("close");
}

/// An address an uncommitted change claims for one account is never `Changed` for another: the
/// second change waits on the unique index and is then `Taken` or the port's error.
pub(super) async fn a_contended_address_is_never_changed_twice<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
) {
    let first = suite.create(Spec::default()).await;
    let second = suite.create(Spec::default()).await;
    let claimed = fresh_email();
    let (holder_db, waiter_db) = (suite.fixture.connect().await, suite.fixture.connect().await);
    let port = suite.port();
    let clock = FixedClock::new(T0 + 1);
    let hold = Hold::default();
    let finished = AtomicBool::new(false);

    let holder = async {
        with_auth_transaction(&holder_db, async |auth| {
            let Locked::Locked { auth, .. } = port
                .lock(auth, AccountKey::Id(first.id))
                .await
                .map_err(SuiteError::Port)?
            else {
                panic!("lock(Id) must find the account");
            };
            let outcome = port
                .set_email(&auth, &claimed, EmailVerification::Verified, &clock)
                .await
                .map_err(SuiteError::Port)?;
            assert_eq!(outcome, EmailChange::Changed);
            hold.held.notify_one();
            hold.release.notified().await;
            Ok::<_, SuiteError<_>>(())
        })
        .await
        .expect("the holder commits");
    };
    let waiter = async {
        hold.held.notified().await;
        let outcome = with_auth_transaction(&waiter_db, async |auth| {
            let Locked::Locked { auth, .. } = port
                .lock(auth, AccountKey::Id(second.id))
                .await
                .map_err(SuiteError::Port)?
            else {
                panic!("lock(Id) must find the account");
            };
            port.set_email(&auth, &claimed, EmailVerification::Verified, &clock)
                .await
                .map_err(SuiteError::Port)
        })
        .await;
        finished.store(true, Ordering::SeqCst);
        outcome
    };
    let controller = async {
        wait_until_blocked(suite.db(), &finished, "a contended set_email").await;
        hold.release.notify_one();
    };
    let ((), outcome, ()) = tokio::join!(holder, waiter, controller);

    match outcome {
        Ok(EmailChange::Taken) | Err(SuiteError::Port(_)) => {}
        other => panic!(
            "an address another transaction claimed is Taken or the port's error, got {other:?}"
        ),
    }
    assert_eq!(suite.get(first.id).await.email, claimed);
    assert_eq!(
        suite.get(second.id).await,
        second,
        "the refused change wrote nothing"
    );
    holder_db.close().await.expect("close");
    waiter_db.close().await.expect("close");
}

/// A write computes from the current row, not from a snapshot this transaction took before the
/// lock: a transaction that read the account, then waited while another one bumped its session
/// version, bumps on top of that bump (`MySQL`'s repeatable-read snapshot would hand a plain
/// re-read the old version, and the second bump would be lost).
pub(super) async fn a_write_after_a_stale_snapshot_uses_the_current_row<F: AccountPortFixture>(
    suite: &Suite<'_, F>,
) {
    let account = suite.create(Spec::default()).await;
    let (early_db, other_db) = (suite.fixture.connect().await, suite.fixture.connect().await);
    let port = suite.port();
    let clock = FixedClock::new(T0 + 1);
    let read = Notify::new();
    let bumped = Notify::new();

    let early = async {
        with_auth_transaction(&early_db, async |auth| {
            // A plain read first: on MySQL it fixes the transaction's snapshot.
            let seen = port
                .find_in(auth.transaction(), AccountKey::Id(account.id))
                .await
                .map_err(SuiteError::Port)?
                .expect("the account");
            read.notify_one();
            bumped.notified().await;
            let Locked::Locked { auth, .. } = port
                .lock(auth, AccountKey::Id(account.id))
                .await
                .map_err(SuiteError::Port)?
            else {
                panic!("lock(Id) must find the account");
            };
            let version = port
                .bump_session_version(&auth, &clock)
                .await
                .map_err(SuiteError::Port)?;
            Ok::<_, SuiteError<_>>((seen.session_version, version))
        })
        .await
        .expect("the early transaction commits")
    };
    let other = async {
        read.notified().await;
        with_auth_transaction(&other_db, async |auth| {
            let Locked::Locked { auth, .. } = port
                .lock(auth, AccountKey::Id(account.id))
                .await
                .map_err(SuiteError::Port)?
            else {
                panic!("lock(Id) must find the account");
            };
            port.bump_session_version(&auth, &clock)
                .await
                .map_err(SuiteError::Port)
        })
        .await
        .expect("the other transaction commits");
        bumped.notify_one();
    };
    let ((seen, version), ()) = tokio::join!(early, other);

    assert_eq!(seen, account.session_version);
    let stored = suite.get(account.id).await;
    assert_eq!(
        (version.value(), stored.session_version.value()),
        (
            account.session_version.value() + 2,
            account.session_version.value() + 2
        ),
        "a write after the lock must compute from the current row, not an earlier snapshot"
    );
    early_db.close().await.expect("close");
    other_db.close().await.expect("close");
}
