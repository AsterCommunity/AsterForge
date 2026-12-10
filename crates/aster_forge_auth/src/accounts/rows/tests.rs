//! The migration set agrees with the entity: names, identifiers, and the migrated schema on every
//! backend (schema equals entity). These need the private entity, so they live beside it; the
//! store and the startup contract are tested through the public API in `tests/accounts.rs`.

use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec};
use aster_forge_db_migration::testing::{
    EntityTable, assert_expand_only, assert_forge_identifiers, assert_schema_equals_entities,
};
use aster_forge_db_migration::{
    ForgeForeignKey, ForgeMigrations, ForgeTableName, MigrationLockOptions, run_product_migrations,
};
use aster_forge_test::database::TestDatabase;
use sea_orm_migration::prelude::*;

use super::entity::{ActiveModel, Entity};
use super::{Insert, insert, insert_with_ids};
use crate::AccountPublicId;
use crate::accounts::ACCOUNTS_DOMAIN;
use crate::accounts::migrations::{
    m20261208_000001_accounts, m20261209_000001_sessions, m20261209_000002_pending_sign_ins,
    m20261209_000003_username_holds, m20261210_000001_registration_expiry,
    m20261210_000002_first_account, m20261211_000001_access_review, migrations, names,
};
use crate::accounts::{AccountStore, AccountStoreError, NewAccount, NewStanding};
use crate::accounts::{first_account, holds};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;
use sea_orm::Set;

/// Every column, in table order.
const COLUMNS: &[&str] = &[
    names::ID,
    names::PUBLIC_ID,
    names::USERNAME,
    names::EMAIL,
    names::EMAIL_STANDING,
    names::EMAIL_PROVEN_AT,
    names::PENDING_EMAIL,
    names::PASSWORD_HASH,
    names::STATUS,
    names::MUST_CHANGE_PASSWORD,
    names::SESSION_VERSION,
    names::DELETED_AT,
    names::CREATED_AT,
    names::UPDATED_AT,
    names::REGISTRATION_EXPIRES_AT,
    names::ACCESS_REVIEW_DUE,
];

/// The entity carries its names as literals; the frozen entry uses [`names`]. They agree.
#[test]
fn the_entity_uses_the_migration_names() {
    let table = TableSpec::of::<Entity>();
    assert_eq!(table.table(), names::TABLE);
    assert_eq!(table.columns(), COLUMNS, "in table order");
    let holds = &holds::tables()[0];
    assert_eq!(holds.table(), names::HOLD_TABLE);
    assert_eq!(
        holds.columns(),
        [names::HOLD_USERNAME, names::HELD_UNTIL],
        "in table order"
    );
    let first = &first_account::tables()[0];
    assert_eq!(first.table(), names::FIRST_ACCOUNT_TABLE);
    assert_eq!(
        first.columns(),
        [names::FIRST_ACCOUNT_ID, names::FIRST_ACCOUNT_CREATED_AT],
        "in table order"
    );
}

/// The set is the accounts domain's, its own beside the auth domain, declares exactly the store's
/// table, and its entry name is a persistent contract.
#[test]
fn the_set_is_the_accounts_domain_with_its_entry() {
    let set = migrations();
    assert_eq!(set.domain(), &ACCOUNTS_DOMAIN);
    assert_eq!(
        set.domain().to_string(),
        "com.astercosm.forge.auth.accounts"
    );
    assert!(
        set.domain()
            .is_within(&ReverseDns::new("com.astercosm.forge.auth"))
    );
    assert_eq!(<AccountStore as ForgeStore>::DOMAIN, ACCOUNTS_DOMAIN);
    assert_eq!(
        <AccountStore as ForgeStore>::tables()
            .iter()
            .map(TableSpec::table)
            .collect::<Vec<_>>(),
        [
            names::TABLE,
            names::SESSIONS_TABLE,
            names::PENDING_TABLE,
            names::HOLD_TABLE,
            names::FIRST_ACCOUNT_TABLE
        ]
    );
    assert_eq!(
        m20261208_000001_accounts::ENTRY.name(),
        "m20261208_000001_accounts"
    );
    assert_eq!(m20261208_000001_accounts::ENTRY.table(), names::TABLE);
    assert_eq!(
        m20261209_000001_sessions::ENTRY.name(),
        "m20261209_000001_sessions"
    );
    assert_eq!(
        m20261209_000001_sessions::ENTRY.table(),
        names::SESSIONS_TABLE
    );
    assert_eq!(
        m20261209_000002_pending_sign_ins::ENTRY.name(),
        "m20261209_000002_pending_sign_ins"
    );
    assert_eq!(
        m20261209_000002_pending_sign_ins::ENTRY.table(),
        names::PENDING_TABLE
    );
    assert_eq!(
        m20261209_000003_username_holds::ENTRY.name(),
        "m20261209_000003_username_holds"
    );
    assert_eq!(
        m20261209_000003_username_holds::ENTRY.table(),
        names::HOLD_TABLE
    );
    assert_eq!(
        m20261210_000001_registration_expiry::NAME,
        "m20261210_000001_registration_expiry"
    );
    assert_eq!(
        m20261210_000002_first_account::ENTRY.name(),
        "m20261210_000002_first_account"
    );
    assert_eq!(
        m20261210_000002_first_account::TABLE.name(),
        m20261210_000002_first_account::ENTRY.name()
    );
    assert_eq!(
        m20261210_000002_first_account::TABLE.table(),
        names::FIRST_ACCOUNT_TABLE
    );
    assert_eq!(
        m20261211_000001_access_review::NAME,
        "m20261211_000001_access_review"
    );
}

/// The registration expiry is an expand step: a nullable column, so an old
/// binary keeps writing rows during a rolling deploy (its accounts get no expiry, as imports).
#[test]
fn the_registration_expiry_only_expands() {
    assert_expand_only(&m20261210_000001_registration_expiry::ENTRY);
}

/// The access review flag is an expand step too: `NOT NULL` with a constant default, so an old
/// binary's insert (no review due) keeps working during a rolling deploy.
#[test]
fn the_access_review_only_expands() {
    assert_expand_only(&m20261211_000001_access_review::ENTRY);
}

#[test]
fn every_identifier_fits_the_postgres_limit() {
    assert_forge_identifiers(&m20261208_000001_accounts::ENTRY);
    assert_forge_identifiers(&m20261209_000003_username_holds::ENTRY);
    assert_forge_identifiers(&m20261210_000001_registration_expiry::ENTRY);
    assert_forge_identifiers(&m20261210_000002_first_account::TABLE);
    assert_forge_identifiers(&m20261211_000001_access_review::ENTRY);
    assert_forge_identifiers(&m20261209_000001_sessions::ENTRY);
    assert_forge_identifiers(&m20261209_000002_pending_sign_ins::ENTRY);
}

fn pending_table() -> EntityTable {
    EntityTable::of::<crate::accounts::entity::pending_sign_in::Entity>()
        .unique_index(
            names::PENDING_TOKEN_HASH_INDEX,
            &[names::PENDING_TOKEN_HASH],
        )
        .index(
            names::PENDING_ACCOUNT_INDEX,
            &[names::PENDING_ACCOUNT_ID, names::PENDING_CREATED_AT],
        )
        .index(names::PENDING_EXPIRY_INDEX, &[names::PENDING_EXPIRES_AT])
        .binary_key(names::PENDING_ID)
        .binary_key(names::PENDING_TOKEN_HASH)
        .foreign_key(ForgeForeignKey::new(
            names::PENDING_ACCOUNT_KEY,
            names::PENDING_ACCOUNT_ID,
            ForgeTableName::new(crate::ACCOUNTS_TABLE),
            "id",
        ))
}

fn session_table() -> EntityTable {
    EntityTable::of::<crate::accounts::entity::session::Entity>()
        .index(
            names::SESSIONS_ACCOUNT_INDEX,
            &[names::SESSION_ACCOUNT_ID, names::SESSION_REVOKED_AT],
        )
        .index(
            names::SESSIONS_EXPIRY_INDEX,
            &[names::SESSION_REFRESH_EXPIRES_AT],
        )
        .unique_index(
            names::SESSIONS_TOKEN_HASH_INDEX,
            &[names::SESSION_TOKEN_HASH],
        )
        .check(m20261209_000001_sessions::kind_check())
        .binary_key(names::SESSION_ID)
        .binary_key(names::SESSION_RESTRICTION)
        .binary_key(names::SESSION_KIND)
        .binary_key(names::SESSION_TOKEN_HASH)
        .binary_key(names::SESSION_CURRENT_REFRESH_JTI)
        .binary_key(names::SESSION_PREVIOUS_REFRESH_JTI)
        .foreign_key(ForgeForeignKey::new(
            names::SESSIONS_ACCOUNT_KEY,
            names::SESSION_ACCOUNT_ID,
            ForgeTableName::new(crate::ACCOUNTS_TABLE),
            "id",
        ))
}

fn account_table() -> EntityTable {
    EntityTable::of::<Entity>()
        .unique_index(names::PUBLIC_ID_INDEX, &[names::PUBLIC_ID])
        .unique_index(names::USERNAME_INDEX, &[names::USERNAME])
        .unique_index(names::EMAIL_INDEX, &[names::EMAIL])
        .index(
            names::CREATED_INDEX,
            &[names::DELETED_AT, names::CREATED_AT, names::ID],
        )
        .index(
            names::STATUS_INDEX,
            &[
                names::DELETED_AT,
                names::STATUS,
                names::CREATED_AT,
                names::ID,
            ],
        )
        .binary_key(names::PUBLIC_ID)
        .binary_key(names::USERNAME)
        .binary_key(names::EMAIL)
        .binary_key(names::EMAIL_STANDING)
        .binary_key(names::PENDING_EMAIL)
        .binary_key(names::PASSWORD_HASH)
        .binary_key(names::STATUS)
}

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

async fn schema_equals_entities(migrated: TestDatabase, expected: TestDatabase) {
    let (migrated_db, expected_db) = (migrated.connect().await, expected.connect().await);
    run_product_migrations::<NoProduct>(
        &migrated_db,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-auth-accounts-schema-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("accounts migrations");
    assert_schema_equals_entities(
        &migrated_db,
        &expected_db,
        ForgeMigrations::new(),
        [
            account_table(),
            session_table(),
            pending_table(),
            holds::entity_table(),
            first_account::entity_table(),
        ],
    )
    .await;
    migrated_db.close().await.expect("close");
    expected_db.close().await.expect("close");
    migrated.cleanup().await;
    expected.cleanup().await;
}

#[tokio::test]
async fn sqlite_schema_equals_entities() {
    schema_equals_entities(
        TestDatabase::sqlite("auth-accounts-schema"),
        TestDatabase::sqlite("auth-accounts-schema"),
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
fn suite() -> &'static aster_forge_test::suite::TestContainerSuite {
    static SUITE: std::sync::OnceLock<aster_forge_test::suite::TestContainerSuite> =
        std::sync::OnceLock::new();
    SUITE.get_or_init(|| aster_forge_test::suite::TestContainerSuite::new("aster-forge-auth"))
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_schema_equals_entities() {
    schema_equals_entities(
        TestDatabase::postgres(suite(), "accounts_migrated").await,
        TestDatabase::postgres(suite(), "accounts_expected").await,
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_schema_equals_entities() {
    schema_equals_entities(
        TestDatabase::mysql(suite(), "accounts_migrated").await,
        TestDatabase::mysql(suite(), "accounts_expected").await,
    )
    .await;
}

fn new_account<'a>(
    username: &'a Username,
    email: &'a NormalizedEmail,
    password: &'a crate::credentials::PasswordHash,
) -> NewAccount<'a> {
    NewAccount {
        username,
        email,
        password,
        standing: NewStanding::Assumed,
        must_change_password: false,
    }
}

/// A connection to `database` after the accounts migrations, the clock they ran with, and a cheap
/// password hash.
async fn migrated_with_hash(
    database: &TestDatabase,
) -> (
    sea_orm::DatabaseConnection,
    aster_forge_db::clock::Clock,
    crate::credentials::PasswordHash,
) {
    let db = database.connect().await;
    let clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(
        aster_forge_utils::time::SystemClock,
    ));
    run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-auth-accounts-public-id-test"),
        clock.clone(),
    )
    .await
    .expect("accounts migrations");
    let password = crate::credentials::PasswordHashRuntime::with_policy(
        crate::credentials::PasswordHashConcurrency::new::<1>(),
        aster_forge_crypto::PasswordHashPolicy::new(
            aster_forge_crypto::PasswordHashWorkFactor::new(8, 1, 1, 32).expect("work factor"),
            aster_forge_crypto::PasswordHashVerificationLimits::new(64, 1, 1, 32).expect("limits"),
        )
        .expect("policy"),
    )
    .hash_password("pw")
    .await
    .expect("hash");
    (db, clock, password)
}

/// A public id that is already taken is replaced once, through `insert`'s id source: a taken id
/// then a fresh one creates the account under the fresh id; two taken ids are
/// `GeneratedKeyTaken` (retryable), never a taken name or address, and write nothing.
async fn a_taken_public_id_is_replaced_once(database: TestDatabase) {
    let (db, clock, password) = migrated_with_hash(&database).await;
    let policy = aster_forge_validation::identity::username::UsernamePolicy::ASCII_4_TO_16;
    let (alice, bobby) = (
        policy.parse("alice").expect("name"),
        policy.parse("bobby").expect("name"),
    );
    let (alice_at, bob_at) = (
        NormalizedEmail::parse("alice@example.com").expect("address"),
        NormalizedEmail::parse("bob@example.com").expect("address"),
    );
    let txn = aster_forge_db::transaction::begin(&db)
        .await
        .expect("begin");
    let Insert::Inserted(first, _) = insert(
        &txn,
        &clock,
        new_account(&alice, &alice_at, &password),
        None,
    )
    .await
    .expect("insert") else {
        panic!("a new account");
    };
    let taken = first.public_id();

    let collided = insert_with_ids(
        &txn,
        &clock,
        new_account(&bobby, &bob_at, &password),
        None,
        || taken,
    )
    .await;
    assert!(
        matches!(&collided, Err(error @ AccountStoreError::GeneratedKeyTaken) if error.is_retryable()),
        "two taken ids"
    );
    let fresh = AccountPublicId::generate();
    let mut ids = [taken, fresh].into_iter();
    let Insert::Inserted(second, _) = insert_with_ids(
        &txn,
        &clock,
        new_account(&bobby, &bob_at, &password),
        None,
        || ids.next().expect("two ids"),
    )
    .await
    .expect("insert") else {
        panic!("a new account under the fresh id");
    };
    assert_eq!(second.public_id(), fresh);
    assert_eq!(ids.next(), None, "exactly two ids were drawn");
    assert!(
        matches!(
            insert_with_ids(
                &txn,
                &clock,
                new_account(&bobby, &alice_at, &password),
                None,
                || taken
            )
            .await,
            Ok(Insert::UsernameTaken)
        ),
        "a taken name is still reported as one"
    );
    assert!(
        matches!(
            insert_with_ids(
                &txn,
                &clock,
                new_account(&policy.parse("carol").expect("name"), &bob_at, &password),
                None,
                || { taken }
            )
            .await,
            Ok(Insert::EmailTaken)
        ),
        "a taken address is still reported as one"
    );
    aster_forge_db::transaction::rollback(txn)
        .await
        .expect("roll back");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn sqlite_a_taken_public_id_is_replaced_once() {
    a_taken_public_id_is_replaced_once(TestDatabase::sqlite("auth-accounts-public-id")).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_a_taken_public_id_is_replaced_once() {
    a_taken_public_id_is_replaced_once(TestDatabase::postgres(suite(), "accounts_public_id").await)
        .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_a_taken_public_id_is_replaced_once() {
    a_taken_public_id_is_replaced_once(TestDatabase::mysql(suite(), "accounts_public_id").await)
        .await;
}

/// An account row written before the first-account entry ran, as master's `create` or the import
/// wrote one.
fn earlier_row(
    username: &str,
    created_at: chrono::DateTime<chrono::Utc>,
    deleted: bool,
) -> ActiveModel {
    ActiveModel {
        public_id: Set(AccountPublicId::generate().to_string()),
        username: Set(username.to_owned()),
        email: Set((!deleted).then(|| format!("{username}@example.com"))),
        email_standing: Set((!deleted).then(|| "assumed".to_owned())),
        email_proven_at: Set(None),
        pending_email: Set(None),
        password_hash: Set(None),
        status: Set(if deleted { "disabled" } else { "active" }.to_owned()),
        must_change_password: Set(false),
        session_version: Set(1),
        deleted_at: Set(deleted.then_some(created_at)),
        created_at: Set(created_at),
        updated_at: Set(created_at),
        registration_expires_at: Set(None),
        // Not a column yet: added by a later entry.
        ..Default::default()
    }
}

/// A database whose accounts predate the first-account entry (the products' adoption databases,
/// an import that ran before it): the entry writes the row from the earliest account, a deleted
/// one included, so `any_ever_in` reads true after the upgrade and first-run setup stays closed.
async fn accounts_from_before_the_entry_are_recorded(database: TestDatabase) {
    use aster_forge_db_migration::ForgeMigrationSet;
    use sea_orm::{ConnectionTrait as _, Statement};

    let db = database.connect().await;
    let clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(
        aster_forge_utils::time::SystemClock,
    ));
    // The account table's columns are checked by the full run only: its entity has columns
    // added by later entries.
    let mut tables: Vec<_> = super::tables()
        .into_iter()
        .filter(|table| table.table() != names::TABLE)
        .collect();
    tables.extend(holds::tables());
    let before = ForgeMigrationSet::new(ACCOUNTS_DOMAIN, tables)
        .entry(m20261208_000001_accounts::ENTRY)
        .entry(m20261209_000001_sessions::ENTRY)
        .entry(m20261209_000002_pending_sign_ins::ENTRY)
        .entry(m20261209_000003_username_holds::ENTRY)
        .entry(m20261210_000001_registration_expiry::ENTRY);
    run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(before),
        &MigrationLockOptions::new("aster-forge-auth-accounts-backfill-test"),
        clock.clone(),
    )
    .await
    .expect("the entries before the first account's");
    let (earliest, later) = (
        chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("time"),
        chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("time"),
    );
    for row in [
        earlier_row("bobby", later, false),
        earlier_row("alice", earliest, true),
    ] {
        // Without reading the row back: the entity has columns the table doesn't have yet.
        <Entity as sea_orm::EntityTrait>::insert(row)
            .exec_without_returning(&db)
            .await
            .expect("an earlier account");
    }

    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(migrations()),
        &MigrationLockOptions::new("aster-forge-auth-accounts-backfill-test"),
        clock,
    )
    .await
    .expect("the rest");
    let store =
        AccountStore::connect_with(&ready, crate::accounts::RegistrationWindow::secs::<3600>())
            .expect("store");
    assert!(
        store.any_ever_in(&db).await.expect("any"),
        "accounts existed before the entry: first-run setup stays closed"
    );
    let recorded: chrono::DateTime<chrono::Utc> = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT {} FROM {}",
                names::FIRST_ACCOUNT_CREATED_AT,
                names::FIRST_ACCOUNT_TABLE
            ),
        ))
        .await
        .expect("query")
        .expect("the row")
        .try_get_by_index(0)
        .expect("created_at");
    assert_eq!(
        recorded, earliest,
        "the earliest account, a deleted one included"
    );
    // Again with the row there (a rerun after an interrupted first run): still one row.
    sea_orm_migration::MigrationTrait::up(
        &m20261210_000002_first_account::ENTRY,
        &SchemaManager::new(&db),
    )
    .await
    .expect("the entry again");
    let rows = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT {} FROM {}",
                names::FIRST_ACCOUNT_CREATED_AT,
                names::FIRST_ACCOUNT_TABLE
            ),
        ))
        .await
        .expect("query");
    assert_eq!(rows.len(), 1, "a rerun writes nothing more");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[tokio::test]
async fn sqlite_accounts_from_before_the_entry_are_recorded() {
    accounts_from_before_the_entry_are_recorded(TestDatabase::sqlite("auth-accounts-backfill"))
        .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_accounts_from_before_the_entry_are_recorded() {
    accounts_from_before_the_entry_are_recorded(
        TestDatabase::postgres(suite(), "accounts_backfill").await,
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn mysql_accounts_from_before_the_entry_are_recorded() {
    accounts_from_before_the_entry_are_recorded(
        TestDatabase::mysql(suite(), "accounts_backfill").await,
    )
    .await;
}
