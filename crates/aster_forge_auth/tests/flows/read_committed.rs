//! A release of an expired name finds the account by a plain read (`lock_expired_hold`'s
//! `live_id_named`) before it waits for the account's lock (#799). A delivery that holds the
//! account meanwhile writes a token and an allowance slot and commits; the release's removal then
//! deletes the account's tokens and slots through `KeyOrdered`. At `REPEATABLE READ` the key reads
//! answered from the snapshot of that first plain read and missed the two new rows, which outlived
//! the account; Forge's write transactions are `READ COMMITTED`, so they are deleted.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::registration::{Answer, answer, registered};
use super::unactivated::limit;
use super::*;

const TOKENS: &str = "aster_forge_auth_verification_tokens";
const SLOTS: &str = "aster_forge_auth_verification_cooldowns";
const ACTIVATION: &str = "com.astercosm.forge.auth.activation";

/// The columns of `table`, in order.
async fn columns(db: &DatabaseConnection, table: &str) -> Vec<String> {
    let schema = match db.get_database_backend() {
        DatabaseBackend::MySql => "DATABASE()",
        _ => "current_schema()",
    };
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_schema = {schema} AND table_name = '{table}' ORDER BY ordinal_position"
        ),
    ))
    .await
    .expect("columns")
    .iter()
    .map(|row| row.try_get_by_index::<String>(0).expect("a name"))
    .collect()
}

/// `INSERT … SELECT` copying `table`'s activation rows, each column of `changed` replaced by its
/// expression.
async fn copy_activation_rows(
    db: &DatabaseConnection,
    table: &str,
    changed: &[(&str, &str)],
) -> String {
    let columns = columns(db, table).await;
    let selected: Vec<String> = columns
        .iter()
        .map(|column| {
            changed
                .iter()
                .find(|(name, _)| name == column)
                .map_or_else(|| column.clone(), |(_, value)| (*value).to_owned())
        })
        .collect();
    format!(
        "INSERT INTO {table} ({}) SELECT {} FROM {table} WHERE purpose = '{ACTIVATION}'",
        columns.join(", "),
        selected.join(", ")
    )
}

/// How many copies outlived every original row of their subject: rows the release should have
/// deleted with the account.
async fn orphaned_copies(
    db: &DatabaseConnection,
    table: &str,
    copy: &str,
    original: &str,
    key: &str,
) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT COUNT(*) FROM {table} c WHERE {copy} AND NOT EXISTS \
             (SELECT 1 FROM {table} o WHERE o.{key} = c.{key} AND {original})"
        ),
    ))
    .await
    .expect("count")
    .expect("a row")
    .try_get_by_index::<i64>(0)
    .expect("a count")
}

/// A delivery holds alice's account and writes a token and an allowance slot while the removal of
/// her expired registration waits for her lock, after its plain read of her account. Once the
/// delivery commits, the removal deletes alice, her name's hold, and every token and slot of hers,
/// the two new ones included.
pub(super) async fn a_release_after_its_plain_read_removes_rows_written_meanwhile(
    backend: Backend,
) {
    use aster_forge_db::testing::lock_wait::{Session, wait_for_lock_waiter};
    use database_support::independent_connections;

    let (database, db) = backend.open().await;
    let world = world(db).await;
    registered(&world, "alice").await;
    assert_eq!(
        answer(&world, "carol", "alice@example.com").await,
        Answer::CheckYourMail,
        "carol is held: alice's address is taken"
    );
    world.clock.set(at(T0 + 3600));
    let copy_token = copy_activation_rows(
        &world.db,
        TOKENS,
        &[
            ("purpose", "'repro.copy'"),
            // The hash is unique: the copy's is the original's reversed.
            ("token_hash", "REVERSE(token_hash)"),
        ],
    )
    .await;
    let copy_slot = copy_activation_rows(&world.db, SLOTS, &[("slot", "slot + 100")]).await;
    let mut connections = independent_connections(&database, 2).await;
    let removal_db = connections.pop().expect("removal");
    let holder = connections.pop().expect("holder");
    let holding = aster_forge_db::transaction::begin_write(&holder)
        .await
        .expect("begin");
    holding
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET updated_at = updated_at WHERE username = 'alice'"
        ))
        .await
        .expect("hold alice");
    holding.execute_sql(&copy_token).await.expect("a new token");
    holding.execute_sql(&copy_slot).await.expect("a new slot");

    let ready = ready_on(&removal_db, &world.clock).await;
    let (removing, _worker) = AccountFlows::new(
        flow_stores(&ready, &removal_db, &world.second_factors),
        world.credentials.clone(),
        world.hooks.clone(),
        policy(PasswordSignIn::Enabled),
        world.mail_wakeup.clone(),
        world.tasks.clone(),
    );
    let session = Session::of(&removal_db).await.unwrap().expect("not SQLite");
    let mut task = tokio::spawn(async move { removing.delete_unactivated(limit()).await });
    wait_for_lock_waiter(
        &world.db,
        &[session],
        &mut task,
        "the removal waits for alice's account, after its plain read",
    )
    .await;
    aster_forge_db::transaction::commit(holding)
        .await
        .expect("commit");
    let removed = task.await.expect("task").expect("upkeep");
    assert_eq!(removed.accounts, 1, "alice is removed");
    assert_eq!(
        orphaned_copies(
            &world.db,
            TOKENS,
            "c.purpose = 'repro.copy'",
            "o.purpose <> 'repro.copy'",
            "subject"
        )
        .await,
        0,
        "the token written while the removal waited goes with alice"
    );
    assert_eq!(
        orphaned_copies(
            &world.db,
            SLOTS,
            "c.slot >= 100",
            "o.slot < 100",
            "subject_digest"
        )
        .await,
        0,
        "the allowance slot written while the removal waited goes with alice"
    );
    holder.close().await.expect("close");
    removal_db.close().await.expect("close");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
