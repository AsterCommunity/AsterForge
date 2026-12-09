//! Worked example: a read-then-write snapshot overwrite (AsterDrive#799).
//!
//! A refresh reads a user's policy group from the database and writes it into
//! an in-process snapshot. When an older read is written after a newer one, the
//! snapshot keeps the stale group. The first test reproduces that with an
//! unserialized refresh; the second observes B waiting on A's per-key lock
//! before it can read, and fails if the lock is removed. `docs/src/content/docs/crates/aster_forge_db.md` walks
//! through both.

use super::super::Scenario;
use crate::DbError;
use crate::ExecuteSql as _;
use crate::connection::{Database, DatabaseConfig};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const USER: i64 = 7;

/// The in-process cache the refresh writes to.
#[derive(Default)]
struct PolicySnapshot(Mutex<HashMap<i64, String>>);

impl PolicySnapshot {
    fn get(&self, user: i64) -> Option<String> {
        self.0.lock().expect("snapshot lock").get(&user).cloned()
    }

    fn set(&self, user: i64, group: String) {
        self.0.lock().expect("snapshot lock").insert(user, group);
    }
}

async fn policy_db() -> DatabaseConnection {
    let db = Database::connect(&DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .open()
    .await
    .expect("sqlite memory database should connect")
    .writer()
    .clone();
    db.execute_sql(&format!(
        "CREATE TABLE user_policy (user_id INTEGER PRIMARY KEY, policy_group TEXT NOT NULL);
         INSERT INTO user_policy VALUES ({USER}, 'g1');"
    ))
    .await
    .expect("schema should be created");
    db
}

async fn read_group(db: &DatabaseConnection, user: i64) -> Result<String, DbError> {
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT policy_group FROM user_policy WHERE user_id = ?",
            [user.into()],
        ))
        .await?
        .ok_or_else(|| {
            DbError::from(sea_orm::DbErr::Custom("user has no policy row".to_owned()))
        })?;
    Ok(row.try_get_by_index(0)?)
}

async fn change_group(db: &DatabaseConnection, group: &str) {
    db.execute_sql(&format!(
        "UPDATE user_policy SET policy_group = '{group}' WHERE user_id = {USER}"
    ))
    .await
    .expect("group should change");
}

/// Unserialized refresh: nothing orders one refresh's read and write against
/// another refresh of the same user.
async fn refresh(
    db: DatabaseConnection,
    snapshot: Arc<PolicySnapshot>,
    user: i64,
) -> Result<(), DbError> {
    let group = read_group(&db, user).await?;
    crate::pause_point!("policy_snapshot.after_read");
    snapshot.set(user, group);
    Ok(())
}

/// One async lock per user. A production version must bound or evict the
/// map; the example keeps it minimal.
#[derive(Default)]
struct KeyLocks(Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>);

impl KeyLocks {
    fn for_key(&self, key: i64) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(self.0.lock().expect("key locks").entry(key).or_default())
    }
}

/// Serialized refresh: the read and the write happen under the user's lock,
/// so a later refresh reads only after the earlier one has written. The
/// `lock_contended` point marks the path where the lock is already held, so a
/// test can observe that a refresh is about to wait for it.
async fn refresh_serialized(
    db: DatabaseConnection,
    snapshot: Arc<PolicySnapshot>,
    locks: Arc<KeyLocks>,
    user: i64,
) -> Result<(), DbError> {
    let lock = locks.for_key(user);
    let _serialized = if let Ok(guard) = lock.try_lock() {
        guard
    } else {
        crate::pause_point!("policy_snapshot.lock_contended");
        lock.lock().await
    };
    let group = read_group(&db, user).await?;
    crate::pause_point!("policy_snapshot.after_read");
    snapshot.set(user, group);
    Ok(())
}

#[tokio::test]
async fn unserialized_refresh_writes_back_the_older_read() {
    let db = policy_db().await;
    let snapshot = Arc::new(PolicySnapshot::default());
    let scenario = Scenario::new();
    let after_read = scenario.arm("policy_snapshot.after_read").expect("arm");

    // A reads g1 and stops before writing it.
    let a = scenario.spawn("a", refresh(db.clone(), Arc::clone(&snapshot), USER));
    let a_paused = after_read.reached().await.expect("a has read");

    // The group changes, and refresh B runs to completion with the new value.
    change_group(&db, "g2").await;
    after_read.pass(1);
    scenario
        .spawn("b", refresh(db.clone(), Arc::clone(&snapshot), USER))
        .join()
        .await
        .expect("b finishes")
        .expect("b refreshes");
    assert_eq!(snapshot.get(USER).as_deref(), Some("g2"));

    // A resumes and overwrites the newer group with its older read.
    a_paused.release();
    a.join().await.expect("a finishes").expect("a refreshes");
    assert_eq!(
        snapshot.get(USER).as_deref(),
        Some("g1"),
        "the race: the snapshot is stale although the database holds g2"
    );
}

#[tokio::test]
async fn per_key_lock_keeps_the_newer_group() {
    let db = policy_db().await;
    let snapshot = Arc::new(PolicySnapshot::default());
    let locks = Arc::new(KeyLocks::default());
    let scenario = Scenario::new();
    let after_read = scenario.arm("policy_snapshot.after_read").expect("arm");

    // A takes the user's lock, reads g1 and stops before writing it.
    let a = scenario.spawn(
        "a",
        refresh_serialized(db.clone(), Arc::clone(&snapshot), Arc::clone(&locks), USER),
    );
    let a_paused = after_read.reached().await.expect("a has read");

    // The group changes and refresh B starts. B finds the user's lock held,
    // so the racy order (B reads and writes while A is paused) cannot happen.
    // Without the lock B never takes this path and the wait fails, naming
    // `policy_snapshot.lock_contended`.
    change_group(&db, "g2").await;
    let contended = scenario
        .arm("policy_snapshot.lock_contended")
        .expect("arm lock_contended");
    let b = scenario.spawn(
        "b",
        refresh_serialized(db.clone(), Arc::clone(&snapshot), Arc::clone(&locks), USER),
    );
    contended
        .reached()
        .await
        .expect("b waits for a's lock")
        .release();
    assert_eq!(after_read.hits(), 1, "b has not read yet");

    // A writes its read; only then does B read, and its newer group lands last.
    a_paused.release();
    a.join().await.expect("a finishes").expect("a refreshes");
    assert_eq!(snapshot.get(USER).as_deref(), Some("g1"));
    let b_paused = after_read.reached().await.expect("b has read");
    assert_eq!((b_paused.task(), b_paused.hit()), ("b", 2));
    b_paused.release();
    b.join().await.expect("b finishes").expect("b refreshes");
    assert_eq!(snapshot.get(USER).as_deref(), Some("g2"));
}

/// The same race when the refresh runs under a caller whose future is not
/// `Send`, as an actix-web handler holding its `HttpRequest`:
/// `Scenario::spawn_local` drives it through the same pause point.
#[tokio::test]
async fn unserialized_refresh_under_a_caller_that_is_not_send() {
    let db = policy_db().await;
    let snapshot = Arc::new(PolicySnapshot::default());
    tokio::task::LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new();
            let after_read = scenario.arm("policy_snapshot.after_read").expect("arm");

            let a_db = db.clone();
            let a_snapshot = Arc::clone(&snapshot);
            let a = scenario.spawn_local("a", async move {
                let request = std::rc::Rc::new(USER);
                let refreshed = refresh(a_db, a_snapshot, *request).await;
                drop(request);
                refreshed
            });
            let a_paused = after_read.reached().await.expect("a has read");
            assert_eq!(a_paused.task(), "a");

            // B is `Send`: one scenario mixes both kinds of task.
            change_group(&db, "g2").await;
            after_read.pass(1);
            scenario
                .spawn("b", refresh(db.clone(), Arc::clone(&snapshot), USER))
                .join()
                .await
                .expect("b finishes")
                .expect("b refreshes");
            assert_eq!(snapshot.get(USER).as_deref(), Some("g2"));

            a_paused.release();
            a.join().await.expect("a finishes").expect("a refreshes");
        })
        .await;
    assert_eq!(
        snapshot.get(USER).as_deref(),
        Some("g1"),
        "the race: the snapshot is stale although the database holds g2"
    );
}
