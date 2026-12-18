//! A product's legacy users copied into the account table (`accounts::import`), on every backend
//! (`SQLite` always; `PostgreSQL` and `MySQL` with `database-container-tests`). The legacy tables
//! have the shapes `AsterDrive` and `AsterYggdrasil` ship, without their unique indexes, so rows a
//! legacy collation let through can be seeded.
//!
//! - **Copy**: every row becomes its account under the rules of `AccountImport`'s table; the
//!   standing follows the confirmed address and the linked identities.
//! - **Refusals**: everything is judged first; every refused value is listed with a fix, and
//!   nothing changes. The fixes make the rows importable.
//! - **Preflight**: the check in a product's upgrade preflight stops a refused upgrade before
//!   anything changes; with the feature `mfa` also the check of its TOTP factors, which belong to
//!   accounts not imported yet.
//! - **Ids**: new accounts continue after the legacy table's high-water mark.
//! - **Reruns**: until the table is moved, every run copies it again; one interrupted at any step
//!   leaves a state a rerun completes.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::future_not_send,
    reason = "test code: a panic fails the test"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "test fixture tables: raw column types on purpose (#713)"
)]

mod database_support;

use std::sync::Arc;

use aster_forge_auth::AccountId;
use aster_forge_auth::AuthConnection;
use aster_forge_auth::accounts::import::{
    AccountImport, AccountImportCheck, AccountImportError, PublicIdSource,
};
use aster_forge_auth::accounts::test_support::create_account;
use aster_forge_auth::accounts::{Account, AccountStore, AccountStoreError, Created, NewAccount};
use aster_forge_auth::credentials::{PasswordHashConcurrency, PasswordHashRuntime};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db::testing::interleave::{InterleaveError, Scenario};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, PreflightConnection, run_product_migrations};
use aster_forge_test::database::TestDatabase;
use aster_forge_utils::time::ManualClock;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::UsernamePolicy;
use chrono::{DateTime, Utc};
use database_support::{Backend, NoProduct, independent_connections, lock};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use sea_orm_migration::prelude::*;

#[path = "account_import/copy.rs"]
mod copy;
#[path = "account_import/interrupted.rs"]
mod interrupted;
#[path = "account_import/order.rs"]
mod order;
#[path = "account_import/preflight.rs"]
mod preflight;
#[path = "account_import/refusals.rs"]
mod refusals;
#[path = "account_import/reshape.rs"]
mod reshape;
#[path = "account_import/reshape_edges.rs"]
mod reshape_edges;
#[path = "account_import/reshape_killed.rs"]
mod reshape_killed;
#[cfg(feature = "mfa")]
#[path = "account_import/totp_preflight.rs"]
mod totp_preflight;

use copy::{
    a_higher_account_counter_is_kept, a_moved_table_is_left_alone,
    a_rerun_copies_the_legacy_table_again, every_row_becomes_its_account,
    new_ids_continue_after_the_high_water_mark, public_ids_come_from_the_legacy_column,
    unconfirmed_accounts_are_listed,
};
use interrupted::an_import_stopped_at_any_step_completes_on_a_rerun;
use order::{a_later_step_makes_the_account_table_the_truth, many_rows_take_several_statements};
use preflight::{
    a_moved_table_passes_the_preflight, a_refused_import_stops_the_upgrade_unchanged,
    an_import_that_does_not_fit_is_a_misconfiguration,
};
use refusals::{
    a_fix_refuses_what_the_import_would, a_refusal_lists_every_value_and_changes_nothing,
    configured_names_are_plain_lowercase_identifiers,
    the_migration_error_lists_refusals_without_addresses,
    the_proposed_fixes_make_the_rows_importable,
};
use reshape::{
    a_reshape_refuses_what_it_cannot_carry, foreign_key_checks_come_back_after_a_failed_modify,
    the_profile_table_keeps_every_key,
};
use reshape_edges::{
    an_adoption_killed_in_the_migration_run_completes, both_postgres_id_forms_lose_their_counter,
    mysql_refuses_keys_it_cannot_keep, only_indexes_on_kept_columns_survive,
    the_sqlite_rebuild_refuses_what_it_would_lose,
};
use reshape_killed::an_adoption_killed_at_any_step_completes;
#[cfg(feature = "mfa")]
use totp_preflight::{
    a_refusal_never_holds_a_factor, a_refused_factor_stops_the_upgrade_unchanged,
    a_run_without_the_keys_is_a_misconfiguration, an_imported_factor_passes_the_preflight,
    legacy_users_that_do_not_fit_are_a_misconfiguration, one_refusal_lists_accounts_and_factors,
    without_any_account_table_no_account_exists,
};

/// The account table.
const TABLE: &str = "aster_forge_auth_accounts";
/// The legacy users table.
const USERS: &str = "users";
/// A product table the legacy users reference.
const GROUPS: &str = "policy_groups";
/// 2027-01-15T08:00:00Z.
const T0: i64 = 1_800_000_000;
const POLICY: UsernamePolicy = UsernamePolicy::ASCII_4_TO_16;

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

/// The legacy tables of a product: `users` (with `public_uuid` when `public_ids`), its linked
/// identities and its passkeys.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `AsterDrive`: no public id.
    Drive,
    /// `AsterYggdrasil`: `public_uuid`, 32 hex digits.
    Yggdrasil,
}

/// The import a product of `shape` configures.
fn import(shape: Shape) -> AccountImport {
    let import = AccountImport::new(USERS, POLICY)
        .linked_identities("external_auth_identities", "user_id")
        .listed_credentials("passkey", "passkeys", "user_id");
    match shape {
        Shape::Drive => import,
        Shape::Yggdrasil => import.public_id(PublicIdSource::Column("public_uuid")),
    }
}

/// `import`'s check of `db`, called as a product's command line calls it.
async fn check(
    import: &AccountImport,
    db: &DatabaseConnection,
) -> Result<AccountImportCheck, AccountImportError> {
    let manager = SchemaManager::new(db);
    import.check(&PreflightConnection::new(&manager)).await
}

/// An empty database on `backend` with the account table, and the legacy tables of `shape`.
async fn open(backend: Backend, shape: Shape) -> (TestDatabase, DatabaseConnection) {
    let (database, db) = backend.open().await;
    run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(at(T0)))),
    )
    .await
    .expect("migrate");
    create_legacy_tables(&db, shape).await;
    (database, db)
}

async fn close(database: TestDatabase, db: DatabaseConnection) {
    db.close().await.expect("close");
    database.cleanup().await;
}

fn backend_is_mysql(db: &DatabaseConnection) -> bool {
    db.get_database_backend() == sea_orm::DatabaseBackend::MySql
}

/// Runs `work` until it reaches the pause point `point` and drops it there: a process killed at
/// that step. On one thread (a `LocalSet`), so the hit the abort releases cannot run on before
/// the abort lands.
async fn killed_at<F>(point: &'static str, work: F)
where
    F: std::future::Future + 'static,
    F::Output: std::fmt::Debug + 'static,
{
    tokio::task::LocalSet::new()
        .run_until(async {
            let scenario = Scenario::new();
            let armed = scenario.arm(point).expect("arm");
            let task = scenario.spawn_local("killed", work);
            let paused = armed.reached().await.expect("the work reaches the step");
            task.abort();
            drop(paused);
            let joined = task.join().await;
            assert!(
                matches!(joined, Err(InterleaveError::TaskCancelled { .. })),
                "killed at {point}: {joined:?}"
            );
            armed.disarm();
        })
        .await;
}

/// A clock reading `seconds`, for fixes.
fn clock(seconds: i64) -> aster_forge_db::clock::Clock {
    aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(at(seconds))))
}

/// The account store, for reading what the import wrote.
async fn store(db: &DatabaseConnection) -> AccountStore {
    let ready = run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(at(T0)))),
    )
    .await
    .expect("migrate");
    AccountStore::connect(&ready, ()).expect("store")
}

/// The legacy users table of `shape`, as the products create it.
fn users_table(backend: sea_orm::DatabaseBackend, shape: Shape) -> TableCreateStatement {
    let id = || {
        ColumnDef::new(Alias::new("id"))
            .big_integer()
            .not_null()
            .auto_increment()
            .primary_key()
            .to_owned()
    };
    let mut users = Table::create();
    users
        .table(Alias::new(USERS))
        .col(id())
        .col(
            ColumnDef::new(Alias::new("policy_group_id"))
                .big_integer()
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new("nickname"))
                .string_len(32)
                .null()
                .unique_key(),
        )
        .foreign_key(
            ForeignKey::create()
                .name("fk_users_policy_group")
                .from(Alias::new(USERS), Alias::new("policy_group_id"))
                .to(Alias::new(GROUPS), Alias::new("id"))
                .on_delete(ForeignKeyAction::Restrict),
        )
        .col(
            ColumnDef::new(Alias::new("username"))
                .string_len(128)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new("email"))
                .string_len(255)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new("password_hash"))
                .string_len(255)
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new("role"))
                .string_len(32)
                .not_null()
                .default("user"),
        )
        .col(
            ColumnDef::new(Alias::new("status"))
                .string_len(16)
                .not_null()
                .default("active"),
        )
        .col(
            ColumnDef::new(Alias::new("must_change_password"))
                .boolean()
                .not_null()
                .default(false),
        )
        .col(
            ColumnDef::new(Alias::new("session_version"))
                .big_integer()
                .not_null()
                .default(1),
        )
        .col(
            ColumnDef::new(Alias::new("pending_email"))
                .string_len(255)
                .null(),
        );
    // The legacy table's UTC timestamps, as `utc_date_time_column` builds them for `backend`.
    let time = |name: &str| {
        let mut column = ColumnDef::new(Alias::new(name));
        if backend == sea_orm::DatabaseBackend::MySql {
            column.custom(Alias::new("datetime(6)"));
        } else {
            column.timestamp_with_time_zone();
        }
        column
    };
    users
        .col(time("email_verified_at").null())
        .col(time("created_at").not_null())
        .col(time("updated_at").not_null());
    if shape == Shape::Yggdrasil {
        users.col(
            ColumnDef::new(Alias::new("public_uuid"))
                .string_len(32)
                .not_null(),
        );
    }
    users
}

/// The legacy tables, as the products create them (unique indexes left out).
async fn create_legacy_tables(db: &DatabaseConnection, shape: Shape) {
    let backend = db.get_database_backend();
    let id = || {
        ColumnDef::new(Alias::new("id"))
            .big_integer()
            .not_null()
            .auto_increment()
            .primary_key()
            .to_owned()
    };
    // A table the users reference, which the profile table keeps referencing.
    db.execute(Table::create().table(Alias::new(GROUPS)).col(id()))
        .await
        .expect("policy groups");
    db.execute(&users_table(backend, shape))
        .await
        .expect("users");
    // Indexes on a kept column, a moved column, and both (one of them unique): only the first
    // survives the reshape, on every backend.
    for (name, columns, unique) in [
        ("idx_users_role", &["role"][..], false),
        ("idx_users_username", &["username"][..], false),
        (
            "idx_users_status_created",
            &["status", "created_at"][..],
            false,
        ),
        ("idx_users_version_id", &["session_version", "id"][..], true),
    ] {
        let mut index = Index::create();
        index.name(name).table(Alias::new(USERS));
        for column in columns {
            index.col(Alias::new(*column));
        }
        if unique {
            index.unique();
        }
        db.execute(&index).await.expect("an index");
    }
    for table in ["external_auth_identities", "passkeys"] {
        db.execute(
            Table::create().table(Alias::new(table)).col(id()).col(
                ColumnDef::new(Alias::new("user_id"))
                    .big_integer()
                    .not_null(),
            ),
        )
        .await
        .expect("a credential table");
    }
}

/// One legacy users row.
#[derive(Clone)]
struct Legacy {
    id: i64,
    username: String,
    email: String,
    password_hash: String,
    status: String,
    verified: bool,
    must_change_password: bool,
    session_version: i64,
    public_uuid: Option<String>,
}

impl Legacy {
    /// An active, confirmed account `id` named `username`, address `<username>@x.example`, with a
    /// public id derived from the id.
    fn new(id: i64, username: &str) -> Self {
        Self {
            id,
            username: username.to_owned(),
            email: format!("{}@x.example", username.to_ascii_lowercase()),
            password_hash: format!("$argon2id$hash-of-{id}"),
            status: "active".to_owned(),
            verified: true,
            must_change_password: false,
            session_version: 1,
            public_uuid: Some(public_uuid(id)),
        }
    }

    fn email(mut self, email: &str) -> Self {
        email.clone_into(&mut self.email);
        self
    }

    fn unverified(mut self) -> Self {
        self.verified = false;
        self
    }
}

/// A version 4 UUID in 32 lowercase hex digits, distinct per `id`.
fn public_uuid(id: i64) -> String {
    format!("{id:08x}00004000800000000000{id:04x}")
}

/// Inserts `rows` into the legacy users table, created and updated an hour apart per id.
async fn seed(db: &DatabaseConnection, shape: Shape, rows: &[Legacy]) {
    for row in rows {
        let mut columns = vec![
            "id",
            "username",
            "email",
            "password_hash",
            "status",
            "must_change_password",
            "session_version",
            "email_verified_at",
            "pending_email",
            "created_at",
            "updated_at",
        ];
        let mut values: Vec<SimpleExpr> = vec![
            row.id.into(),
            row.username.clone().into(),
            row.email.clone().into(),
            row.password_hash.clone().into(),
            row.status.clone().into(),
            row.must_change_password.into(),
            row.session_version.into(),
            row.verified.then(|| at(T0 - 3600)).into(),
            Some("pending@x.example").into(),
            at(T0 + row.id * 3600).into(),
            at(T0 + row.id * 3600 + 60).into(),
        ];
        if shape == Shape::Yggdrasil {
            columns.push("public_uuid");
            values.push(row.public_uuid.clone().into());
        }
        let mut insert = Query::insert();
        insert
            .into_table(Alias::new(USERS))
            .columns(columns.into_iter().map(Alias::new))
            .values_panic(values);
        // An id of 0 stays 0 on MySQL too, as the product's rows have it.
        let backend = db.get_database_backend();
        aster_forge_db_migration::legacy::insert_keeping_ids(db, backend.build(&insert))
            .await
            .expect("a legacy user");
    }
}

/// Inserts confirmed users named `names` through the table's id counter, as the product does,
/// so the counter's high-water mark is the one a real table has.
async fn seed_counted(db: &DatabaseConnection, names: &[&str]) {
    for name in names {
        let mut insert = Query::insert();
        insert
            .into_table(Alias::new(USERS))
            .columns(
                [
                    "username",
                    "email",
                    "password_hash",
                    "email_verified_at",
                    "created_at",
                    "updated_at",
                ]
                .map(Alias::new),
            )
            .values_panic([
                (*name).into(),
                format!("{name}@x.example").into(),
                "$argon2id$x".into(),
                at(T0).into(),
                at(T0).into(),
                at(T0).into(),
            ]);
        db.execute(&insert).await.expect("a legacy user");
    }
}

/// Inserts a row naming `user` into `table` (`external_auth_identities` or `passkeys`).
async fn credential(db: &DatabaseConnection, table: &str, user: i64) {
    execute(
        db,
        &format!("INSERT INTO {table} (user_id) VALUES ({user})"),
    )
    .await;
}

async fn execute(db: &DatabaseConnection, sql: &str) {
    db.execute_sql(sql).await.expect("statement");
}

async fn scalar<T: sea_orm::TryGetable>(db: &DatabaseConnection, sql: &str) -> Option<T> {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        sql.to_owned(),
    ))
    .await
    .expect("query")
    .map(|row| row.try_get_by_index::<T>(0).expect("value"))
}

async fn account_rows(db: &DatabaseConnection) -> i64 {
    scalar::<i64>(db, &format!("SELECT COUNT(*) FROM {TABLE}"))
        .await
        .expect("count")
}

/// The live account `id`, read through the store.
async fn account(store: &AccountStore, db: &DatabaseConnection, id: i64) -> Account {
    store
        .find_in(db, AccountId::new(id))
        .await
        .expect("find")
        .expect("the account")
}

/// A hasher with a work factor cheap enough for tests.
fn hasher() -> PasswordHashRuntime {
    PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::new::<1>(),
        PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(8, 1, 1, 32).expect("work factor"),
            PasswordHashVerificationLimits::new(64, 1, 1, 32).expect("limits"),
        )
        .expect("policy"),
    )
}

/// Registers a new account the way a product does, right after the import.
async fn register(store: &AccountStore, db: &DatabaseConnection, name: &str) -> Account {
    let username = POLICY.parse(name).expect("username");
    let email = NormalizedEmail::parse(&format!("{name}@new.example")).expect("address");
    let password = hasher().hash_password("pw").await.expect("hash");
    with_transaction(&AuthConnection::new(db), async |auth| {
        let created = create_account(
            store,
            auth,
            NewAccount {
                username: &username,
                email: &email,
                password: &aster_forge_auth::accounts::test_support::new_password_hash(
                    password.clone(),
                ),
                must_change_password: false,
                status: aster_forge_auth::accounts::AccountStatus::Active,
            },
        )
        .await?;
        Ok::<_, AccountStoreError>(match created {
            Created::Held(held) => held.account().clone(),
            Created::UsernameTaken
            | Created::EmailTaken(_)
            | Created::SignInAgain
            | Created::Refused => {
                panic!("registration refused")
            }
        })
    })
    .await
    .expect("registration")
}

database_support::backend_tests! {
    every: [
        every_row_becomes_its_account,
        unconfirmed_accounts_are_listed,
        public_ids_come_from_the_legacy_column,
        a_refusal_lists_every_value_and_changes_nothing,
        the_proposed_fixes_make_the_rows_importable,
        a_fix_refuses_what_the_import_would,
        the_migration_error_lists_refusals_without_addresses,
        configured_names_are_plain_lowercase_identifiers,
        new_ids_continue_after_the_high_water_mark,
        a_rerun_copies_the_legacy_table_again,
        a_moved_table_is_left_alone,
        an_import_stopped_at_any_step_completes_on_a_rerun,
        a_later_step_makes_the_account_table_the_truth,
        many_rows_take_several_statements,
        a_higher_account_counter_is_kept,
        the_profile_table_keeps_every_key,
        a_reshape_refuses_what_it_cannot_carry,
        foreign_key_checks_come_back_after_a_failed_modify,
        only_indexes_on_kept_columns_survive,
        both_postgres_id_forms_lose_their_counter,
        the_sqlite_rebuild_refuses_what_it_would_lose,
        mysql_refuses_keys_it_cannot_keep,
        an_adoption_killed_at_any_step_completes,
        an_adoption_killed_in_the_migration_run_completes,
        a_refused_import_stops_the_upgrade_unchanged,
        a_moved_table_passes_the_preflight,
        an_import_that_does_not_fit_is_a_misconfiguration,
        #[cfg(feature = "mfa")]
        a_refused_factor_stops_the_upgrade_unchanged,
        #[cfg(feature = "mfa")]
        one_refusal_lists_accounts_and_factors,
        #[cfg(feature = "mfa")]
        an_imported_factor_passes_the_preflight,
        #[cfg(feature = "mfa")]
        without_any_account_table_no_account_exists,
        #[cfg(feature = "mfa")]
        legacy_users_that_do_not_fit_are_a_misconfiguration,
        #[cfg(feature = "mfa")]
        a_run_without_the_keys_is_a_misconfiguration,
        #[cfg(feature = "mfa")]
        a_refusal_never_holds_a_factor,
    ],
}
