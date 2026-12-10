//! Deleting an account, step 1 of the two-step deletion (design §2.9): one transaction leaves
//! nothing that reaches the account, the product's purge task commits with it or not at all, the
//! name is kept or released, and nothing deletes or hands over an account by itself.

use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::path::Path;

use aster_forge_auth::accounts::{AccountStatus, DeletedLock};
use aster_forge_auth::flows::{AdminOutcome, FlowError, NameAfterDeletion, PasswordReset};
use aster_forge_auth::mfa::RecoveryCodeCount;
use aster_forge_auth::sessions::{Actor, AdminLock, Recency};
use aster_forge_auth::stage::Mfa;

use super::activation::last_link;
use super::admin::{administer, find_account, mfa, sessions, sign_in};
use super::reset::confirm_reset;
use super::*;

/// Every column of a Forge table that names an account, from the schema snapshots of every
/// crate, and what a deletion does with it. A new one fails here until it is classified (and,
/// if Forge deletes it, checked below).
const ACCOUNT_COLUMNS: [(&str, &str, Fate); 7] = [
    ("aster_forge_auth_sessions", "account_id", Fate::Deleted),
    (
        "aster_forge_auth_pending_sign_ins",
        "account_id",
        Fate::Deleted,
    ),
    ("aster_forge_auth_totp_factors", "account_id", Fate::Deleted),
    (
        "aster_forge_auth_recovery_codes",
        "account_id",
        Fate::Deleted,
    ),
    // The product's `remove_credentials_in` calls `ExternalIdentityStore::delete_account_in`
    // (`aster_forge_external_auth` depends on this crate, not the other way round).
    (
        "aster_forge_external_auth_identities",
        "account_id",
        Fate::ProductHook,
    ),
    // An offer to link a provider's identity to the account: it expires within minutes, and
    // taking it locks the account live, which a deleted account refuses.
    (
        "aster_forge_external_auth_pending_flows",
        "offer_account_id",
        Fate::Kept,
    ),
    // History keeps the id: the row stays (soft deletion), so the id names one account forever.
    ("aster_forge_audit_logs", "user_id", Fate::Kept),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    Deleted,
    ProductHook,
    Kept,
}

/// The columns named like an account key (`account_id`, `*_account_id`, `user_id`) or holding a
/// foreign key to the account table, in every crate's `SQLite` schema snapshot.
fn scanned_account_columns() -> BTreeSet<(String, String)> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = BTreeSet::new();
    for krate in std::fs::read_dir(&crates).expect("crates") {
        let schema = krate.expect("crate").path().join("schema/sqlite");
        let Ok(files) = std::fs::read_dir(&schema) else {
            continue;
        };
        for file in files {
            let path = file.expect("file").path();
            let table = path
                .file_stem()
                .expect("stem")
                .to_string_lossy()
                .into_owned();
            let text = std::fs::read_to_string(&path).expect("snapshot");
            for line in text.lines() {
                let Some(def) = line.strip_prefix("table def \"") else {
                    if let Some(fk) = line.strip_prefix("table def FOREIGN KEY ( \"")
                        && line.contains("REFERENCES \"aster_forge_auth_accounts\"")
                    {
                        let column = fk.split('"').next().expect("column").to_owned();
                        found.insert((table.clone(), column));
                    }
                    continue;
                };
                let column = def.split('"').next().expect("column");
                if column == "account_id" || column.ends_with("_account_id") || column == "user_id"
                {
                    found.insert((table.clone(), column.to_owned()));
                }
            }
        }
    }
    found
}

async fn count(world: &World, sql: &str) -> i64 {
    let row = world
        .db
        .query_one_raw(Statement::from_string(world.db.get_database_backend(), sql))
        .await
        .expect("count")
        .expect("a row");
    row.try_get_by_index::<i64>(0).expect("count")
}

/// Gives `id` a password hash, a pending sign-in, a TOTP factor and recovery codes, the way the
/// stores write them: what a deletion must take (`lock_deleted` refuses a deleted row that still
/// has a hash).
async fn second_factor_rows(world: &World, id: i64) {
    let backend = world.db.get_database_backend();
    world
        .db
        .execute_sql(&format!(
            "UPDATE {ACCOUNTS_TABLE} SET password_hash = 'a password hash' WHERE id = {id}"
        ))
        .await
        .expect("password");
    let marks = |n: usize| {
        (1..=n)
            .map(|index| match backend {
                DatabaseBackend::Postgres => format!("${index}"),
                _ => "?".to_owned(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let pending: [Value; 6] = [
        format!("pending-{id}").into(),
        id.into(),
        at(T0).into(),
        at(T0 + 300).into(),
        1_i64.into(),
        format!("{id:064}").into(),
    ];
    world
        .db
        .execute_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "INSERT INTO aster_forge_auth_pending_sign_ins (id, account_id, created_at, \
                 expires_at, session_version, token_hash) VALUES ({})",
                marks(6)
            ),
            pending,
        ))
        .await
        .expect("pending sign-in");
    let totp: [Value; 2] = [id.into(), at(T0).into()];
    world
        .db
        .execute_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "INSERT INTO aster_forge_auth_totp_factors (account_id, updated_at) VALUES ({})",
                marks(2)
            ),
            totp,
        ))
        .await
        .expect("totp factor");
    let store = mfa(world);
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let held = hold(&accounts, auth, AccountId::new(id)).await;
        store
            .replace_recovery_codes_in(held.advance::<Mfa>().auth(), RecoveryCodeCount::new::<2>())
            .await
            .map(|_| ())
    })
    .await
    .expect("recovery codes");
}

/// The rows of `id` in every table Forge deletes, and its link subject.
async fn rows_of(world: &World, id: i64) -> Vec<(String, i64)> {
    let mut rows = Vec::new();
    for (table, column, fate) in ACCOUNT_COLUMNS {
        if fate == Fate::Deleted {
            let sql = format!("SELECT COUNT(*) FROM {table} WHERE {column} = {id}");
            rows.push((table.to_owned(), count(world, &sql).await));
        }
    }
    let links = format!(
        "SELECT COUNT(*) FROM aster_forge_auth_verification_tokens WHERE subject = 'account:{id}'"
    );
    rows.push(("links".to_owned(), count(world, &links).await));
    rows
}

/// Every Forge table with an account column is classified; a deletion leaves no row of the
/// account in the ones Forge deletes (sessions, pending sign-ins, second factors, links and codes)
/// and none of its allowance slots, runs the product's credentials and step 1, marks the row
/// deleted with its name kept, and leaves another account alone. Its reset link is dead.
pub(super) async fn a_deletion_leaves_nothing_that_reaches_the_account(backend: Backend) {
    let classified: BTreeSet<(String, String)> = ACCOUNT_COLUMNS
        .iter()
        .map(|(table, column, _)| ((*table).to_owned(), (*column).to_owned()))
        .collect();
    assert_eq!(
        scanned_account_columns(),
        classified,
        "every account column of a Forge table is classified"
    );
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let sessions = sessions(&world).await;
    for id in [21, 22] {
        seed(&world.db, id, "proven", "active").await;
        sign_in(&world, &sessions, id).await;
        second_factor_rows(&world, id).await;
    }
    deliver(
        &world,
        &[
            (MailFlow::PasswordReset, "user21@example.com"),
            (MailFlow::PasswordReset, "user22@example.com"),
        ],
    )
    .await;
    let link = last_link(&world, "user21@example.com").await;
    let other = rows_of(&world, 22).await;
    assert!(
        rows_of(&world, 21).await.iter().all(|(_, rows)| *rows > 0),
        "every table has a row of the account before"
    );
    let slots = count(
        &world,
        "SELECT COUNT(*) FROM aster_forge_auth_verification_cooldowns",
    )
    .await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        administer(
            &world,
            &flows,
            21,
            AdminChange::Delete(NameAfterDeletion::Reserve)
        )
        .await,
        (AdminOutcome::Done, false)
    );
    for (table, rows) in rows_of(&world, 21).await {
        assert_eq!(rows, 0, "{table}: no row of the deleted account");
    }
    assert_eq!(
        rows_of(&world, 22).await,
        other,
        "another account keeps its rows"
    );
    assert!(
        count(
            &world,
            "SELECT COUNT(*) FROM aster_forge_auth_verification_cooldowns"
        )
        .await
            < slots,
        "the account's allowance slots went"
    );
    assert_eq!(
        *world.hooks.0.credentials_removed.lock().expect("removed"),
        [AccountId::new(21)]
    );
    assert_eq!(
        *world.hooks.0.deleted.lock().expect("deleted"),
        [AccountId::new(21)]
    );
    assert!(matches!(
        confirm_reset(&flows, &link, "a new password").await,
        PasswordReset::LinkNotValid
    ));
    let audits = world.audits().await;
    assert!(audits.contains(&(
        AccountEvent::Administered(AdminAction::Delete),
        AccountId::new(21),
        "admin".to_owned()
    )));
    let deleted = deleted(&world, 21).await.expect("deleted");
    assert_eq!(deleted.0, "user21", "the name is kept");
    assert!(
        world
            .accounts
            .find_in(&world.db, AccountId::new(21))
            .await
            .expect("find")
            .is_none(),
        "nothing live reads it"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The deleted account `id` as `lock_deleted` reads it: its name and when it was deleted.
async fn deleted(world: &World, id: i64) -> Option<(String, DateTime<Utc>)> {
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok::<_, aster_forge_auth::accounts::AccountStoreError>(
            match accounts.lock_deleted(auth, AccountId::new(id)).await? {
                DeletedLock::Held(held) => Some((
                    held.account().username().to_owned(),
                    held.account().deleted_at(),
                )),
                DeletedLock::NotDeleted => None,
            },
        )
    })
    .await
    .expect("lock deleted")
}

/// The product's step 1 records its purge task in the deletion's transaction: the task and the
/// deletion commit together, and a failing hook rolls both back with everything else.
pub(super) async fn the_purge_task_commits_with_the_deletion(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    world
        .db
        .execute_sql("CREATE TABLE product_purge_tasks (account_id BIGINT NOT NULL PRIMARY KEY)")
        .await
        .expect("purge tasks");
    world.hooks.0.purge_table.store(true, Ordering::SeqCst);
    let sessions = sessions(&world).await;
    seed(&world.db, 23, "proven", "active").await;
    sign_in(&world, &sessions, 23).await;
    let (flows, _worker) = world.flows();
    world.hooks.0.fail_deletion.store(true, Ordering::SeqCst);
    let failed = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AdminLock::Held(held) = world
            .accounts
            .lock_for_admin(auth, &Actor::Offline, AccountId::new(23), Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("live");
        };
        flows
            .administer_in(
                held,
                &[AdminChange::Delete(NameAfterDeletion::Release)],
                &"admin",
            )
            .await
            .map(|done| done.outcome())
    })
    .await;
    assert!(matches!(failed, Err(FlowError::Hook(_))));
    let tasks = "SELECT COUNT(*) FROM product_purge_tasks";
    assert_eq!(
        count(&world, tasks).await,
        0,
        "no task without the deletion"
    );
    let account = find_account(&world, 23).await;
    assert_eq!(
        account.status(),
        AccountStatus::Active,
        "the account is untouched"
    );
    assert_eq!(account.username(), "user23");
    assert_eq!(
        count(
            &world,
            "SELECT COUNT(*) FROM aster_forge_auth_sessions WHERE account_id = 23"
        )
        .await,
        1,
        "its session stays"
    );
    world.hooks.0.fail_deletion.store(false, Ordering::SeqCst);
    assert_eq!(
        administer(
            &world,
            &flows,
            23,
            AdminChange::Delete(NameAfterDeletion::Release)
        )
        .await
        .0,
        AdminOutcome::Done
    );
    assert_eq!(
        count(&world, tasks).await,
        1,
        "the task committed with the deletion"
    );
    assert_eq!(
        deleted(&world, 23).await.expect("deleted").0,
        "~23",
        "the name released"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A kept name stays the deleted account's until the product releases it; released, it may be
/// registered again, by a new account with a new id. A deletion is alone in its batch.
pub(super) async fn a_kept_name_is_released_on_demand(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 24, "proven", "active").await;
    let (flows, _worker) = world.flows();
    let both = with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AdminLock::Held(held) = world
            .accounts
            .lock_for_admin(auth, &Actor::Offline, AccountId::new(24), Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("live");
        };
        flows
            .administer_in(
                held,
                &[
                    AdminChange::EndSessions,
                    AdminChange::Delete(NameAfterDeletion::Reserve),
                ],
                &"admin",
            )
            .await
            .map(|done| done.outcome())
    })
    .await;
    assert!(matches!(both, Err(FlowError::ConflictingChanges)));
    assert_eq!(
        administer(
            &world,
            &flows,
            24,
            AdminChange::Delete(NameAfterDeletion::Reserve)
        )
        .await
        .0,
        AdminOutcome::Done
    );
    assert_eq!(
        super::registration::answer(&world, "user24", "someone@example.com").await,
        super::registration::Answer::UsernameTaken,
        "the kept name is taken"
    );
    let release = async || {
        let accounts = world.accounts.clone();
        with_transaction(&AuthConnection::new(&world.db), async |auth| {
            let DeletedLock::Held(mut held) =
                accounts.lock_deleted(auth, AccountId::new(24)).await?
            else {
                panic!("deleted");
            };
            accounts.release_name_in(&mut held).await
        })
        .await
        .expect("release")
    };
    assert!(release().await, "released");
    assert!(!release().await, "released once");
    super::registration::registered(&world, "user24").await;
    let new = super::registration::find(&world, "user24")
        .await
        .expect("a new account");
    assert_ne!(
        new.id(),
        AccountId::new(24),
        "a new account, never the deleted one"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// Nothing deletes or hands over an account by itself: a year later, with every upkeep run, the
/// live, disabled and deleted accounts are as they were; the deleted account's former address
/// registers a new account (a new id), and the deleted one stays deleted.
pub(super) async fn nothing_deletes_or_hands_over_an_account_by_itself(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 25, "proven", "active").await;
    seed(&world.db, 26, "proven", "disabled").await;
    seed(&world.db, 27, "unchecked", "active").await;
    let (flows, _worker) = world.flows();
    assert_eq!(
        administer(
            &world,
            &flows,
            27,
            AdminChange::Delete(NameAfterDeletion::Reserve)
        )
        .await
        .0,
        AdminOutcome::Done
    );
    let before = (
        find_account(&world, 25).await,
        find_account(&world, 26).await,
        deleted(&world, 27).await,
    );
    world.clock.set(at(T0 + 366 * 86_400));
    let limit = NonZeroU32::new(100).expect("limit");
    flows.delete_unactivated(limit).await.expect("unactivated");
    sessions(&world)
        .await
        .delete_expired(limit)
        .await
        .expect("sessions");
    world
        .cooldowns
        .delete_expired(limit)
        .await
        .expect("cooldowns");
    assert_eq!(
        (
            find_account(&world, 25).await,
            find_account(&world, 26).await,
            deleted(&world, 27).await,
        ),
        before,
        "every account as it was"
    );
    super::registration::registered(&world, "newcomer").await;
    let newcomer = super::registration::find(&world, "newcomer")
        .await
        .expect("new");
    assert_ne!(newcomer.id(), AccountId::new(27));
    assert_eq!(
        deleted(&world, 27).await,
        before.2,
        "the deleted account stays deleted"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}
