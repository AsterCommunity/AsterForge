//! Worked example: a read-then-write snapshot overwrite (AsterDrive#799).
//!
//! A refresh reads a user's policy group from the database and writes it into
//! an in-process snapshot. When an older read is written after a newer one, the
//! snapshot keeps the stale group. The first test reproduces that with an
//! unserialized refresh; the second shows a per-key lock rules the order out,
//! and fails if the lock is removed. `docs/crates/aster_forge_db.md` walks
//! through both.

use super::super::Scenario;
use crate::DbError;
use crate::connection::{DatabaseConfig, connect};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const USER: i64 = 7;
/// How long the serialized test waits to show that B stays blocked. Only the
/// unfixed code could finish the wait early, so a slow runner cannot make the
/// test fail spuriously.
const BLOCKED: Duration = Duration::from_millis(300);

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
    let db = connect(&DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .await
    .expect("sqlite memory database should connect");
    db.execute_unprepared(&format!(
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
        .ok_or_else(|| DbError::database_operation("user has no policy row"))?;
    Ok(row.try_get_by_index(0)?)
}

async fn change_group(db: &DatabaseConnection, group: &str) {
    db.execute_unprepared(&format!(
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
/// so a later refresh reads only after the earlier one has written.
async fn refresh_serialized(
    db: DatabaseConnection,
    snapshot: Arc<PolicySnapshot>,
    locks: Arc<KeyLocks>,
    user: i64,
) -> Result<(), DbError> {
    let lock = locks.for_key(user);
    crate::pause_point!("policy_snapshot.before_lock");
    let _serialized = lock.lock().await;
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

    // The group changes and refresh B starts, getting as far as the lock.
    change_group(&db, "g2").await;
    let before_lock = scenario
        .arm("policy_snapshot.before_lock")
        .expect("arm before_lock");
    let b = scenario.spawn(
        "b",
        refresh_serialized(db.clone(), Arc::clone(&snapshot), Arc::clone(&locks), USER),
    );
    before_lock
        .reached()
        .await
        .expect("b reaches the lock")
        .release();

    // The racy order is now impossible: B cannot read while A holds the lock.
    // Without the lock B reads at once and this wait succeeds.
    assert!(
        tokio::time::timeout(BLOCKED, after_read.reached())
            .await
            .is_err(),
        "b must not read while a holds the user's lock"
    );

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
