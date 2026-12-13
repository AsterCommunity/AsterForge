//! Deleting an account, step 1 of the two-step deletion (design §2.9): one transaction leaves
//! nothing that reaches the account, the product's purge task commits with it or not at all, the
//! name is kept or released, and nothing deletes or hands over an account by itself.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_auth::accounts::lifecycle::NameAfterDeletion;
use aster_forge_auth::verification::ExpiredRows as _;
use std::num::NonZeroU32;

use aster_forge_auth::accounts::{AccountStatus, DeletedAccount};
use aster_forge_auth::flows::{AccountDeletion, FlowError, NameRelease, PasswordReset};
#[cfg(feature = "mfa")]
use aster_forge_auth::mfa::RecoveryCodeCount;
use aster_forge_auth::sessions::{Actor, AdminLock, DeletedAdminLock, Recency};

use super::activation::last_link;
#[cfg(feature = "mfa")]
use super::admin::mfa;
use super::admin::{find_account, sessions, sign_in};
use super::deletion_tables::{Class, Fate, TABLES};
use super::reset::confirm_reset;
use super::*;

/// Deletes `id` from the server's command line, in its own transaction.
pub(super) async fn delete(
    world: &World,
    flows: &AccountFlows<Hooks>,
    id: i64,
    name: NameAfterDeletion,
) -> Result<AccountDeletion, FlowError<HookFailed>> {
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let AdminLock::Held(held) = accounts
            .lock_for_admin(auth, &Actor::Offline, AccountId::new(id), Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("live");
        };
        flows.delete_account_in(held, name, &"admin").await
    })
    .await
}

/// Deletes `id`, which the product allows.
pub(super) async fn deleted_now(
    world: &World,
    flows: &AccountFlows<Hooks>,
    id: i64,
    name: NameAfterDeletion,
) -> DeletedAccount {
    match delete(world, flows, id, name).await.expect("delete") {
        AccountDeletion::Deleted(account) => account,
        AccountDeletion::Refused => panic!("allowed"),
    }
}

/// Releases the name of the deleted account `id` from the command line.
async fn release(world: &World, flows: &AccountFlows<Hooks>, id: i64) -> NameRelease {
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        let DeletedAdminLock::Held(held) = accounts
            .lock_deleted_for_admin(auth, &Actor::Offline, AccountId::new(id), Recency::Any)
            .await
            .map_err(FlowError::Accounts)?
        else {
            panic!("deleted");
        };
        flows.release_deleted_name_in(held, &"admin").await
    })
    .await
    .expect("release")
}

pub(super) async fn count(world: &World, sql: &str) -> i64 {
    let row = world
        .db
        .query_one_raw(Statement::from_string(world.db.get_database_backend(), sql))
        .await
        .expect("count")
        .expect("a row");
    row.try_get_by_index::<i64>(0).expect("count")
}

/// Gives `id` a password hash, a pending sign-in, and with `mfa` a TOTP factor and recovery codes, the way the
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
    // The second factors with feature `mfa` (without it their tables are not there).
    #[cfg(feature = "mfa")]
    {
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
                .replace_recovery_codes_in(held, RecoveryCodeCount::new::<2>())
                .await
                .map(|_| ())
        })
        .await
        .expect("recovery codes");
    }
}

/// The rows of `id` in every table Forge deletes (keyed by the account's id, or its link
/// subject).
async fn rows_of(world: &World, id: i64) -> Vec<(String, i64)> {
    let mut rows = Vec::new();
    for (table, class) in TABLES {
        let Class::AccountOwned(columns, Fate::DeletedByForge) = class else {
            continue;
        };
        // Without feature `mfa` the second-factor tables are not migrated.
        #[cfg(not(feature = "mfa"))]
        if matches!(
            table,
            "aster_forge_auth_totp_factors" | "aster_forge_auth_recovery_codes"
        ) {
            continue;
        }
        let key = match columns {
            ["account_id"] => format!("account_id = {id}"),
            ["subject"] => format!("subject = 'account:{id}'"),
            // The account's slots are keyed by a digest: counted in all by the test.
            ["subject_digest"] => continue,
            other => panic!("{table}: {other:?} not counted"),
        };
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE {key}");
        rows.push((table.to_owned(), count(world, &sql).await));
    }
    rows
}

/// A deletion leaves no row of the account in the tables Forge deletes
/// ([`Fate::DeletedByForge`]: sessions, pending sign-ins, second factors, links and codes) and
/// none of its allowance slots, runs the product's credentials and step 1, marks the row deleted
/// with its name kept, answers what is left of it, and leaves another account alone. Its reset
/// link is dead; the audit names the account as it was.
pub(super) async fn a_deletion_leaves_nothing_that_reaches_the_account(backend: Backend) {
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
    let left = deleted_now(&world, &flows, 21, NameAfterDeletion::Reserve).await;
    assert_eq!(left.id(), AccountId::new(21));
    assert_eq!(left.username(), "user21", "the name is kept");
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
    assert_eq!(
        deleted,
        (left.username().to_owned(), left.deleted_at()),
        "the answer is what the lock reads"
    );
    assert_eq!(
        world
            .hooks
            .0
            .audited_live
            .lock()
            .expect("audited")
            .as_slice(),
        [(AdminAction::Delete, AccountStatus::Active)],
        "the deletion's audit names the account as it was"
    );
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

/// The deleted account `id` as Forge's lock of a deleted account reads it: its name and when it
/// was deleted.
async fn deleted(world: &World, id: i64) -> Option<(String, DateTime<Utc>)> {
    let accounts = world.accounts.clone();
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        Ok::<_, aster_forge_auth::accounts::AccountStoreError>(
            match accounts
                .lock_deleted_for_admin(auth, &Actor::Offline, AccountId::new(id), Recency::Any)
                .await?
            {
                DeletedAdminLock::Held(held) => Some((
                    held.target().username().to_owned(),
                    held.target().deleted_at(),
                )),
                DeletedAdminLock::NotDeleted | DeletedAdminLock::SignInAgain => None,
            },
        )
    })
    .await
    .expect("lock deleted")
}

/// Forge queues the account purge in the deletion's transaction (`AccountPurge`, in the product's
/// task queue): the task and the deletion commit together, and a failing hook rolls both back with
/// everything else.
pub(super) async fn the_purge_task_commits_with_the_deletion(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    let sessions = sessions(&world).await;
    seed(&world.db, 23, "proven", "active").await;
    sign_in(&world, &sessions, 23).await;
    let (flows, _worker) = world.flows();
    world.hooks.0.fail_deletion.store(true, Ordering::SeqCst);
    let failed = delete(&world, &flows, 23, NameAfterDeletion::Release).await;
    assert!(matches!(failed, Err(FlowError::Hook(_))));
    let tasks = "SELECT COUNT(*) FROM aster_forge_tasks \
        WHERE kind = 'com.astercosm.forge.auth.account_purge' \
        AND namespace = 'com.example.test' AND payload_json LIKE '%\"account_id\":23%'";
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
    let left = deleted_now(&world, &flows, 23, NameAfterDeletion::Release).await;
    assert_eq!(left.username(), "~23", "the answer has the released name");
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

/// The product decides a deletion and a release (each refusal audited, nothing else written). A
/// kept name stays the deleted account's until released, once; then a new account with a new id
/// may register it.
pub(super) async fn a_kept_name_is_released_on_demand(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    seed(&world.db, 24, "proven", "active").await;
    let (flows, _worker) = world.flows();
    // The product refuses: audited, nothing else.
    world.hooks.0.refuse_admin.store(true, Ordering::SeqCst);
    assert!(matches!(
        delete(&world, &flows, 24, NameAfterDeletion::Reserve).await,
        Ok(AccountDeletion::Refused)
    ));
    assert_eq!(
        find_account(&world, 24).await.status(),
        AccountStatus::Active
    );
    world.hooks.0.refuse_admin.store(false, Ordering::SeqCst);
    deleted_now(&world, &flows, 24, NameAfterDeletion::Reserve).await;
    assert_eq!(
        super::registration::answer(&world, "user24", "someone@example.com").await,
        super::registration::Answer::UsernameTaken,
        "the kept name is taken"
    );
    world.hooks.0.refuse_admin.store(true, Ordering::SeqCst);
    assert_eq!(release(&world, &flows, 24).await, NameRelease::Refused);
    world.hooks.0.refuse_admin.store(false, Ordering::SeqCst);
    assert_eq!(release(&world, &flows, 24).await, NameRelease::Released);
    assert_eq!(
        release(&world, &flows, 24).await,
        NameRelease::AlreadyReleased
    );
    assert_eq!(
        admin_events_of(&world.audits().await, 24),
        [
            AccountEvent::AdministrationRefused(AdminAction::Delete),
            AccountEvent::Administered(AdminAction::Delete),
            AccountEvent::AdministrationRefused(AdminAction::ReleaseName),
            AccountEvent::Administered(AdminAction::ReleaseName),
        ],
        "each decision audited, a release once"
    );
    assert_eq!(
        *world.hooks.0.audited_deleted.lock().expect("audited"),
        [(AdminAction::ReleaseName, "~24".to_owned())],
        "the release's audit names the account as released"
    );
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
    deleted_now(&world, &flows, 27, NameAfterDeletion::Reserve).await;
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

/// The administrative events of account `id`, in order.
fn admin_events_of(audits: &[(AccountEvent, AccountId, String)], id: i64) -> Vec<AccountEvent> {
    audits
        .iter()
        .filter(|(event, account, _)| {
            account.get() == id
                && matches!(
                    event,
                    AccountEvent::Administered(_) | AccountEvent::AdministrationRefused(_)
                )
        })
        .map(|(event, _, _)| *event)
        .collect()
}

/// Ids are never reused, even after the one row ever hard-deleted (a registration that never
/// activated, past its window) had the highest id: the next account gets a higher one, so a
/// deleted account's history can't name a newcomer.
pub(super) async fn ids_are_never_reused(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world(db).await;
    super::registration::registered(&world, "ghost").await;
    let ghost = super::registration::find(&world, "ghost")
        .await
        .expect("ghost")
        .id();
    let (flows, _worker) = world.flows();
    world.clock.set(at(T0 + 7200));
    flows
        .delete_unactivated(NonZeroU32::new(100).expect("limit"))
        .await
        .expect("upkeep");
    assert!(
        super::registration::find(&world, "ghost").await.is_none(),
        "the row is gone"
    );
    super::registration::registered(&world, "newcomer").await;
    let newcomer = super::registration::find(&world, "newcomer")
        .await
        .expect("newcomer")
        .id();
    assert!(newcomer > ghost, "{newcomer:?} after {ghost:?}");
    world.db.close().await.expect("close");
    database.cleanup().await;
}
