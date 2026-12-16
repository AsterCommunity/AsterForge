//! The account flows that mail a link, through the public API, on every backend (`SQLite` always;
//! `PostgreSQL` and `MySQL` with `database-container-tests`), with a hand-set clock and hooks
//! that record what the product would do.
//!
//! - **Request rows** (design §3.2, §3.3): a password reset for every account state, unknown and
//!   changed addresses, no profile, not admitted; the activation mail for every state; the
//!   allowance of a new link and of the live link mailed again, and a used-up one.
//! - **What is lost**: a request whose transaction keeps failing is dropped after three retries,
//!   with nothing written and no allowance taken; a panicking request is dropped and the worker
//!   goes on.
//! - **The worker** (`SQLite`): refused before it runs and after it ends, drained on shutdown,
//!   one entry per waiting address, a full queue answered alike with one WARN per episode.
//! - **The request path** (`SQLite`): malformed input refused; no store call before queueing (the
//!   database is closed), and no difference between a known and an unknown address beyond noise.
//! - **Registration and activation**: a taken address answered and held like a free one, the
//!   mail after the commit, the activation with the password.
#![expect(
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

#[expect(
    dead_code,
    reason = "the shared support module serves the other store targets too"
)]
mod account_support;
// Its container connections serve `flows/races.rs`, on `PostgreSQL` and `MySQL` only.
#[cfg_attr(
    not(feature = "database-container-tests"),
    expect(
        dead_code,
        reason = "the shared support module serves the other store targets too"
    )
)]
mod database_support;

use aster_forge_auth::accounts::lifecycle::{
    AccountEvent, AdminAction, AdminChange, ExpiredRegistration, PasswordChangeDue, Permission,
};
#[cfg(feature = "mfa")]
use aster_forge_auth::cookies::CookieHeaders;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use account_support::hold;
use aster_forge_audit::AuditLogCreate;
use aster_forge_auth::accounts::lifecycle::ResetCredentials;
use aster_forge_auth::accounts::{Account, AccountStatus, AccountStore, AdminActor};
use aster_forge_auth::credentials::{
    CredentialVerifier, LoginBackoff, PasswordHashConcurrency, PasswordHashRuntime,
};
#[cfg(feature = "mfa")]
use aster_forge_auth::flows::EmailCodePolicy;
use aster_forge_auth::flows::{
    AccountFlows, AccountHooks, AdminRequest, AuditedAccount, DeferredMailWorker, DeliveryDeadline,
    FlowAudit, FlowMail, FlowPolicy, FlowStores, LinkAllowances, MailFlow, MailPolicies,
    MailPolicy, PASSWORD_RESET, PasswordSignIn, RegistrationWindow, RequestRefused, SecondFactors,
};
#[cfg(feature = "mfa")]
use aster_forge_auth::mfa::{MfaSecretKeys, MfaStore};
use aster_forge_auth::verification::{
    Allowance, AllowanceCount, AllowanceWindow, CooldownKey, CooldownPeriod, CooldownStore,
    CooldownSubject, Lifetime, TokenKeys, TokenTtl, VerificationSubject,
};
#[cfg(feature = "mfa")]
use aster_forge_auth::verification::{CodeAttempts, CodeDigits, CodePolicy};
use aster_forge_auth::{ACCOUNTS_TABLE, AccountId, AccountPublicId, AuthConnection};
use aster_forge_cache::{CacheMetrics, MemoryCache};
use aster_forge_crypto::MasterKey;
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db::transaction::TransactionRef;
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use aster_forge_mail::{MailOutboxCreate, MailSupersede, MailTemplateCode};
use aster_forge_tasks::TaskWakeup;
use aster_forge_utils::idempotency_key::IdempotencyKey;
use aster_forge_utils::time::{ManualClock, TimeSource};
use aster_forge_utils::url::PublicSiteOrigins;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::UsernamePolicy;
use chrono::{DateTime, Utc};
use database_support::{Backend, NoProduct, lock};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, Value};
use tokio::sync::{Semaphore, oneshot};
use tokio::task::JoinHandle;

/// 2027-01-15T08:00:00Z.
const T0: i64 = 1_800_000_000;

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("time")
}

// --- Hooks --------------------------------------------------------------------------------------

/// A mail in the outbox: a link, or the taken-address notice.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sent {
    flow: MailFlow,
    to: String,
    /// The link's secret; empty for the taken-address notice.
    link: String,
    /// When the link stops working; `None` for the notice.
    expires_at: Option<DateTime<Utc>>,
    repeat: bool,
    /// Whether a newer mail of the flow to the address replaced it before it was sent (#149):
    /// its payload is cleared, so `link` and `expires_at` are empty and `repeat` false.
    superseded: bool,
}

/// What the product's hooks do, and what they saw.
#[derive(Default)]
struct Record {
    no_profile: Mutex<HashSet<AccountId>>,
    not_admitted: Mutex<HashSet<AccountId>>,
    /// `flow_mail` fails, retryably, this many more times.
    failing_mails: AtomicU32,
    mail_attempts: AtomicU32,
    panic_for: Mutex<Option<AccountId>>,
    profile_locks: AtomicU32,
    /// When set, `lock_profile_in` waits for a permit: holds deliveries.
    gate: Mutex<Option<Arc<Semaphore>>>,
    /// When set, `admits_in` waits for a permit: holds a delivery under the account's lock.
    admission_gate: Mutex<Option<Arc<Semaphore>>>,
    admissions_entered: AtomicU32,
    /// `lock_profile_in` locks the product's profile row (`product_profiles`, by account id):
    /// a hook that waits on the database.
    profile_row_lock: std::sync::atomic::AtomicBool,
    /// `lock_profile_in` sleeps this long first: a hook that waits on the network.
    profile_sleep: Mutex<Option<std::time::Duration>>,
    /// `flow_audit` fails, not retryably, this many more times.
    failing_audits: AtomicU32,
    /// `flow_mail` composes another address and a key of its own (a product bug).
    stray_row: std::sync::atomic::AtomicBool,
    /// The product's audit scope declines every entry (audit off): `flow_audit` returns `None`.
    audit_off: std::sync::atomic::AtomicBool,
    /// Accounts the product removed its rows of, as `remove_unactivated_in` was asked.
    removed: Mutex<Vec<AccountId>>,
    /// Accounts `remove_unactivated_in` keeps.
    keep: Mutex<HashSet<AccountId>>,
    /// Accounts `remove_unactivated_in` fails for.
    fail_removal: Mutex<HashSet<AccountId>>,
    /// Accounts whose credentials the product removed, as `remove_credentials_in` was asked.
    credentials_removed: Mutex<Vec<AccountId>>,
    /// Accounts the product ran its step 1 of a deletion for, as `account_deleted_in` was asked.
    deleted: Mutex<Vec<AccountId>>,
    /// `account_deleted_in` fails.
    fail_deletion: std::sync::atomic::AtomicBool,
    /// Rows of `product_content` one purge batch deletes; 0 when the test made no such table.
    purge_batch: AtomicU32,
    /// Purge batches that fail after deleting their rows, retryably, before the next succeeds.
    failing_purges: AtomicU32,
    /// Purge batches that fail after deleting their rows, not retryably (before the retryable
    /// ones).
    fatal_purges: AtomicU32,
    /// Each purge batch's deleted ids, with whether its transaction committed, as its effects
    /// saw them.
    purged: Mutex<Vec<(Vec<i64>, bool)>>,
    /// The deleted accounts `purge_deleted_in` was asked for.
    purge_calls: Mutex<Vec<AccountId>>,
    /// The account each administrative audit named while live, with its status, for the
    /// deletion's audit.
    audited_live: Mutex<Vec<(AdminAction, AccountStatus)>>,
    /// The name each administrative audit of a deleted account named.
    audited_deleted: Mutex<Vec<(AdminAction, String)>>,
    /// What `account_created_in` was told: the account a provider created, and its display name.
    #[cfg(feature = "external")]
    created: Mutex<Vec<(AccountId, Option<String>)>>,
    /// `email_code_factor_in` says email codes are a second factor of these accounts.
    #[cfg(feature = "mfa")]
    email_codes: Mutex<HashSet<AccountId>>,
    /// `admits_new_address_in` refuses every address.
    refuse_address: std::sync::atomic::AtomicBool,
    /// What `account_recovered_in` was told: the account, and whether its credentials went.
    recovered: Mutex<Vec<(AccountId, ResetCredentials)>>,
    /// `may_administer_in` refuses every request.
    refuse_admin: std::sync::atomic::AtomicBool,
    /// `may_administer_in` refuses renames.
    refuse_rename: std::sync::atomic::AtomicBool,
    /// What `may_administer_in` was asked: the actor and the action.
    admin_asked: Mutex<Vec<(AdminActor, AdminAction)>>,
    /// `may_administer_in` makes a plain read first, as a product reading its own rows does.
    admin_reads: std::sync::atomic::AtomicBool,
}

/// A hook's failure: retryable (a deadlock in the product's statements, say) or not.
#[derive(Debug)]
struct HookFailed {
    retryable: bool,
}

impl std::fmt::Display for HookFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the test hook failed")
    }
}

impl std::error::Error for HookFailed {}

#[derive(Clone, Default)]
struct Hooks(Arc<Record>);

/// The template of `flow`'s mail.
/// The template of the "password changed" notice a reset queues.
const PASSWORD_CHANGED: MailTemplateCode = MailTemplateCode::new("password_changed");
/// The template of the notice that an administrator removed the second factors.
#[cfg(feature = "mfa")]
const SECOND_FACTOR_REMOVED: MailTemplateCode = MailTemplateCode::new("second_factor_removed");

const fn template(flow: MailFlow) -> MailTemplateCode {
    match flow {
        MailFlow::PasswordReset => MailTemplateCode::new("password_reset"),
        MailFlow::Activation => MailTemplateCode::new("activation"),
        MailFlow::AddressTaken => MailTemplateCode::new("address_taken"),
        MailFlow::EmailChange => MailTemplateCode::new("email_change"),
    }
}

const FLOWS: [MailFlow; 4] = [
    MailFlow::PasswordReset,
    MailFlow::Activation,
    MailFlow::AddressTaken,
    MailFlow::EmailChange,
];

// --- Accounts, stores, policy -------------------------------------------------------------------

/// An account row in `standing` and `status`, named `user<id>` / `user<id>@example.com`.
async fn seed(db: &DatabaseConnection, id: i64, standing: &str, status: &str) {
    let backend = db.get_database_backend();
    let placeholders = (1..=11)
        .map(|index| match backend {
            DatabaseBackend::Postgres => format!("${index}"),
            _ => "?".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let proven_at: Option<DateTime<Utc>> = (standing == "proven").then(|| at(T0 - 100));
    let values: [Value; 11] = [
        id.into(),
        AccountPublicId::generate().to_string().into(),
        format!("user{id}").into(),
        format!("user{id}@example.com").into(),
        standing.into(),
        proven_at.into(),
        status.into(),
        false.into(),
        1_i64.into(),
        at(T0 - 1000).into(),
        at(T0 - 1000).into(),
    ];
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "INSERT INTO {ACCOUNTS_TABLE} (id, public_id, username, email, email_standing, \
             email_proven_at, status, must_change_password, session_version, created_at, \
             updated_at) VALUES ({placeholders})"
        ),
        values,
    ))
    .await
    .expect("an account row");
}

fn allowance(windows: &[(u64, u64)]) -> Allowance {
    let windows: Vec<AllowanceWindow> = windows
        .iter()
        .map(|&(count, secs)| {
            AllowanceWindow::new(
                AllowanceCount::try_from(count).expect("count"),
                CooldownPeriod::try_from(secs).expect("period"),
            )
        })
        .collect();
    Allowance::new(&windows).expect("allowance")
}

/// Links of an hour; one new link an hour and two repeats a day (distinct periods: windows of one
/// period would share their slots).
fn policy(password_sign_in: PasswordSignIn) -> FlowPolicy {
    policy_on(password_sign_in, product_hooks::origins())
}

/// [`policy`] with these public origins.
fn policy_on(password_sign_in: PasswordSignIn, origins: PublicSiteOrigins) -> FlowPolicy {
    let mail = || {
        MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            LinkAllowances::new(allowance(&[(1, 3600)]), allowance(&[(2, 86_400)])),
        )
    };
    FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        password_sign_in,
        MailPolicies {
            password_reset: mail(),
            activation: LinkAllowances::new(allowance(&[(1, 3600)]), allowance(&[(2, 86_400)])),
            email_change: mail(),
        },
        #[cfg(feature = "mfa")]
        email_codes(),
        allowance(&[(1, 3600), (3, 86_400)]),
        origins,
    )
    .with_registration_window(REGISTRATION_WINDOW)
}

/// The tests' registration window: an hour, as long as their links live.
const REGISTRATION_WINDOW: RegistrationWindow = RegistrationWindow::secs::<3600>();

/// Six-digit email codes of three attempts for ten minutes, one a minute per account and address.
#[cfg(feature = "mfa")]
fn email_codes() -> EmailCodePolicy {
    EmailCodePolicy::new(
        CodePolicy::new(
            CodeDigits::new::<6>(),
            CodeAttempts::new::<3>(),
            Lifetime::new(TokenTtl::secs::<600>()),
        ),
        allowance(&[(1, 60)]),
    )
}

/// The passwords' hasher, cheap for tests.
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

/// The product's verifier: the default backoff (three failures, then a wait) on a memory cache,
/// reading `clock`.
async fn verifier(clock: &Arc<ManualClock>) -> CredentialVerifier<UsernamePolicy> {
    use aster_forge_auth::credentials as c;
    let cache: Arc<dyn aster_forge_cache::CacheBackend> =
        Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    let limiter = aster_forge_cache::GcraLimiter::new(
        Arc::clone(&cache),
        aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
        Arc::new(aster_forge_utils::time::SystemClock),
    );
    // A bucket these flows never empty.
    let roomy = aster_forge_cache::GcraLimitConfig::new(
        std::num::NonZeroU64::MIN,
        std::num::NonZeroU32::new(1000).unwrap(),
    );
    let policy = c::LoginBackoffPolicy::new(
        c::DEFAULT_LOGIN_BACKOFF_THRESHOLD,
        c::DEFAULT_LOGIN_BACKOFF_WINDOW,
        c::DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
        c::DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
        c::AttemptBucket {
            limit: roomy.unwrap(),
            fallback: aster_forge_cache::GcraFallback::Local,
        },
    );
    let namespace = aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login");
    let limiter = limiter.await.unwrap();
    let backoff = LoginBackoff::new(cache, limiter, namespace, policy.unwrap(), clock.clone());
    CredentialVerifier::new(hasher(), backoff, UsernamePolicy::ASCII_4_TO_16)
        .await
        .expect("verifier")
}

fn master() -> MasterKey {
    MasterKey::new("k".repeat(16) + &"0123456789abcdef".repeat(2)).expect("key")
}

/// The product's startup on `db`, its stores reading `clock` (a rerun finds nothing to migrate).
async fn ready_on(db: &DatabaseConnection, clock: &Arc<ManualClock>) -> ForgeReady {
    let migrations = ForgeMigrations::new()
        .extend(aster_forge_auth::accounts::migrations())
        .extend(aster_forge_auth::verification::migrations())
        .extend(aster_forge_mail::migrations())
        .extend(aster_forge_audit::migrations())
        .extend(aster_forge_tasks::migrations());
    // Second factors with feature `mfa`; without it the product has none (`NoSecondFactors`,
    // which refuses a database with the MFA tables).
    #[cfg(feature = "mfa")]
    let migrations = migrations.extend(aster_forge_auth::mfa::migrations());
    // The flows' executors delete the account's external identities with feature `external`.
    #[cfg(feature = "external")]
    let migrations = migrations.extend(aster_forge_auth::external::store::migrations());
    run_product_migrations::<NoProduct>(
        db,
        migrations,
        &lock(),
        aster_forge_db::clock::Clock::new(clock.clone() as Arc<dyn TimeSource>),
    )
    .await
    .expect("migrate")
}

/// The flows' stores of `ready`, migrated on `db`; the audit store's writer handles are `db` too.
fn flow_stores(
    ready: &ForgeReady,
    db: &DatabaseConnection,
    second_factors: &SecondFactors,
) -> FlowStores {
    FlowStores::connect(
        ready,
        TokenKeys::derive(&master()),
        CooldownKey::derive(&master()),
        aster_forge_utils::id::RuntimeId::generate(),
        &aster_forge_audit::AuditLogStore::connect(
            ready,
            aster_forge_db::DbHandles::single(db.clone()),
        )
        .expect("audit store"),
        second_factors.clone(),
    )
    .expect("stores")
}

struct World {
    db: DatabaseConnection,
    clock: Arc<ManualClock>,
    ready: ForgeReady,
    credentials: CredentialVerifier<UsernamePolicy>,
    accounts: AccountStore,
    cooldowns: CooldownStore,
    hooks: Hooks,
    /// The outbox consumer's wakeup the flows notify.
    mail_wakeup: TaskWakeup,
    /// The product's task queue, where a deletion queues the account purge.
    tasks: aster_forge_tasks::TaskQueue,
    /// The second-factor step: the MFA store with feature `mfa`, none without (the products'
    /// two shapes; `NoSecondFactors` refuses a database with the MFA tables).
    second_factors: SecondFactors,
}

async fn world(db: DatabaseConnection) -> World {
    let clock = Arc::new(ManualClock::new(at(T0)));
    let ready = ready_on(&db, &clock).await;
    #[cfg(feature = "mfa")]
    let second_factors = SecondFactors::Mfa(
        MfaStore::connect(&ready, MfaSecretKeys::new(master())).expect("mfa store"),
    );
    #[cfg(not(feature = "mfa"))]
    let second_factors = SecondFactors::None(
        aster_forge_auth::sign_in::NoSecondFactors::connect(&ready)
            .await
            .expect("no second factors"),
    );
    let tasks = aster_forge_tasks::TaskQueue::new(
        aster_forge_tasks::TaskStore::connect(&ready, aster_forge_utils::id::RuntimeId::generate())
            .expect("task store"),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test"),
    );
    World {
        second_factors,
        credentials: verifier(&clock).await,
        accounts: AccountStore::connect(&ready, ()).expect("accounts"),
        cooldowns: CooldownStore::connect(&ready, CooldownKey::derive(&master()))
            .expect("cooldowns"),
        db,
        clock,
        ready,
        hooks: Hooks::default(),
        mail_wakeup: TaskWakeup::default(),
        tasks,
    }
}

impl World {
    /// The mails in the outbox, oldest first.
    async fn mails(&self) -> Vec<Sent> {
        self.db
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT template_code, to_address, payload_json, status \
                 FROM aster_forge_mail_outbox \
                 WHERE template_code NOT IN ('password_changed', 'second_factor_removed', \
                 'address_in_use', 'email_changed', 'email_code', 'invitation') \
                 ORDER BY id",
            ))
            .await
            .expect("outbox rows")
            .into_iter()
            .map(|row| {
                let text = |index| row.try_get_by_index::<String>(index).expect("text");
                let template_code = text(0);
                let payload: serde_json::Value =
                    serde_json::from_str(&text(2)).expect("payload JSON");
                Sent {
                    flow: FLOWS
                        .into_iter()
                        .find(|flow| template(*flow).as_str() == template_code)
                        .expect("a flow's template"),
                    to: text(1),
                    link: product_hooks::linked(&payload),
                    expires_at: payload["expires_at"]
                        .as_i64()
                        .map(|seconds| DateTime::from_timestamp(seconds, 0).expect("time")),
                    repeat: payload["repeat"].as_bool().unwrap_or_default(),
                    superseded: text(3) == "superseded",
                }
            })
            .collect()
    }

    /// The audit entries (event, account, request context), oldest first.
    async fn audits(&self) -> Vec<(AccountEvent, AccountId, String)> {
        self.db
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT action, user_id, user_agent FROM aster_forge_audit_logs ORDER BY id",
            ))
            .await
            .expect("audit rows")
            .into_iter()
            .map(|row| {
                let action_name = row.try_get_by_index::<String>(0).expect("action");
                (
                    every_event()
                        .find(|event| event.as_str() == action_name)
                        .expect("an account event"),
                    AccountId::new(row.try_get_by_index::<i64>(1).expect("user")),
                    row.try_get_by_index::<String>(2).expect("context"),
                )
            })
            .collect()
    }

    fn flows(&self) -> (AccountFlows<Hooks>, DeferredMailWorker<Hooks>) {
        self.flows_with(policy(PasswordSignIn::Enabled))
    }

    fn flows_with(&self, policy: FlowPolicy) -> (AccountFlows<Hooks>, DeferredMailWorker<Hooks>) {
        AccountFlows::new(
            flow_stores(&self.ready, &self.db, &self.second_factors),
            self.credentials.clone(),
            self.hooks.clone(),
            policy,
            self.mail_wakeup.clone(),
            self.tasks.clone(),
        )
    }

    /// The verification link rows.
    async fn links(&self) -> i64 {
        self.db
            .query_one_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT COUNT(*) FROM aster_forge_auth_verification_tokens",
            ))
            .await
            .expect("count")
            .expect("a row")
            .try_get_by_index::<i64>(0)
            .expect("count")
    }

    /// The idempotency keys of the outbox rows and of the audit rows, paired oldest first.
    async fn delivery_keys(&self) -> Vec<(String, String)> {
        let keys = |table: &'static str| async move {
            self.db
                .query_all_raw(Statement::from_string(
                    self.db.get_database_backend(),
                    format!("SELECT idempotency_key FROM {table} ORDER BY id"),
                ))
                .await
                .expect("keys")
                .into_iter()
                .map(|row| row.try_get_by_index::<String>(0).expect("key"))
                .collect::<Vec<_>>()
        };
        let outbox = keys("aster_forge_mail_outbox").await;
        let audit = keys("aster_forge_audit_logs").await;
        assert_eq!(outbox.len(), audit.len(), "an audit row per outbox row");
        outbox.into_iter().zip(audit).collect()
    }

    /// The slots `account`'s password reset allowance holds.
    async fn reset_slots(&self, account: i64) -> usize {
        let accounts = self.accounts.clone();
        let subject = with_transaction(&AuthConnection::new(&self.db), async |auth| {
            VerificationSubject::account_of(
                hold(&accounts, auth, AccountId::new(account)).await.auth(),
            )
        })
        .await
        .expect("subject");
        self.cooldowns
            .slots(&PASSWORD_RESET, CooldownSubject::Subject(&subject))
            .await
            .expect("slots")
            .len()
    }
}

// --- Backends -----------------------------------------------------------------------------------

/// One in-memory `SQLite` database.
async fn memory_db() -> DatabaseConnection {
    let mut options = sea_orm::ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    sea_orm::Database::connect(options).await.expect("sqlite")
}

/// The flows' futures fit the stack budget (`flows/stack.rs`).
#[tokio::test]
async fn sqlite_stack_budget() {
    Box::pin(stack::the_flow_futures_fit_the_stack_budget()).await;
}

database_support::backend_tests! {
    every: [
        password_reset_rows,
        activation_rows,
        the_allowance_of_new_links_and_repeats,
        a_failing_request_is_dropped_and_takes_nothing,
        a_panicking_request_is_dropped_and_the_worker_goes_on,
        a_request_retried_once_mails_and_audits_once,
        a_dropped_worker_rolls_its_delivery_back,
        a_failing_audit_rolls_the_mail_back,
        a_mailed_link_writes_its_outbox_and_audit_rows,
        a_declined_audit_still_mails,
        forge_owns_the_key_and_the_recipient,
        a_second_reset_supersedes_the_unsent_first,
        a_delivered_mail_wakes_the_outbox_consumer,
        registration_mails_the_link_after_the_commit,
        a_stopped_worker_still_registers_and_a_resend_mails,
        an_assumed_registration_mails_and_holds_nothing,
        an_assumed_registration_signs_in_with_its_first_factor,
        password_sign_in_off_refuses_every_registration,
        the_registration_window_follows_the_policy,
        a_taken_address_answers_as_a_free_one,
        taken_address_notices_have_their_own_allowance,
        a_hold_answers_as_an_account_would,
        the_activation_needs_the_password,
        the_activation_clears_the_allowance,
        a_live_link_is_refused_for_a_changed_account,
        password_sign_in_off_activates_without_a_sign_in,
        a_dead_link_checks_no_password,
        an_unparseable_username_cannot_activate,
        a_reset_sets_the_password,
        each_password_change_keeps_its_notice,
        an_unproven_reset_removes_credentials,
        a_refused_reset_writes_only_its_audit,
        links_issued_before_a_reset_die_with_it,
        password_sign_in_off_refuses_the_reset,
        a_reset_proves_an_account_awaiting_activation,
        a_required_password_change_signs_out_everywhere,
        a_temporary_password_ends_the_reset_links,
        a_temporary_password_keeps_the_standing,
        disabling_ends_the_reset_links,
        activation_by_an_administrator_ends_the_window,
        removing_second_factors_ends_sessions,
        a_rename_claims_the_name,
        the_product_decides_and_the_actor_is_audited,
        new_passwords_meet_the_policy_and_are_hashed_as_typed,
        stored_passwords_outside_the_policy_still_sign_in,
        the_validator_and_the_hash_agree,
        a_batch_is_applied_in_order,
        a_refused_batch_writes_nothing,
        the_checks_read_the_batch_so_far,
        a_deletion_leaves_nothing_that_reaches_the_account,
        the_purge_task_commits_with_the_deletion,
        a_kept_name_is_released_on_demand,
        nothing_deletes_or_hands_over_an_account_by_itself,
        ids_are_never_reused,
        a_change_keeps_this_session_and_ends_the_rest,
        a_restricted_session_goes_on_unrestricted,
        a_refused_change_writes_nothing,
        a_change_after_sessions_ended_is_refused,
        a_change_ends_every_other_way_in,
        a_stale_session_proves_itself_with_the_current_password,
        #[cfg(feature = "mfa")]
        a_totp_account_changes_with_its_code,
        #[cfg(feature = "mfa")]
        a_verifying_passkey_is_the_second_factor,
        #[cfg(feature = "external")]
        an_unproven_reset_removes_the_external_identities,
        the_purge_runs_the_products_batches_until_done,
        a_purge_of_a_live_or_unknown_account_runs_no_batch,
        a_failing_batch_rolls_back_and_is_retried,
        a_fatal_batch_ends_the_purge_failed,
        five_retryable_failures_end_the_purge_failed,
        a_failed_purge_is_retried_until_it_finishes,
        a_canceled_purge_is_queued_again,
        a_live_purge_is_not_duplicated,
        the_reconcile_is_bounded,
        a_reset_past_the_window_is_refused,
        an_unactivated_account_is_removed_after_its_window,
        the_account_upkeep_removes_an_expired_registration,
        activation_links_end_with_the_window,
        a_window_change_applies_to_later_links,
        an_account_activated_meanwhile_stays,
        a_referenced_account_is_skipped,
        kept_and_failing_accounts_do_not_stall_the_removal,
        an_imported_account_is_never_removed,
        a_store_error_ends_the_run,
        the_last_removal_keeps_setup_closed,
        a_name_is_freed_alike_behind_a_backlog,
        a_hold_taken_while_placeholders_go_survives,
        the_command_line_creates_an_assumed_account,
        the_administrator_is_judged_and_audited,
        the_product_chooses_the_recency_of_the_sign_in,
        password_sign_in_off_refuses_a_creation,
        a_refused_creation_writes_no_account,
        the_product_decides_who_may_create,
        an_administrator_waives_a_password_change,
        a_waiver_with_a_temporary_password_ends_a_due_review,
        a_change_is_confirmed_in_the_accounts_session,
        a_taken_address_answers_alike,
        a_new_address_needs_a_recent_sign_in,
        only_the_accounts_session_confirms,
        an_address_taken_meanwhile_spends_the_link,
        the_policy_and_the_allowance_decide,
        a_reset_ends_a_pending_change,
        an_administrator_changes_the_address,
        #[cfg(feature = "mfa")]
        a_code_signs_in_and_proves_an_assumed_address,
        #[cfg(feature = "mfa")]
        codes_go_only_to_vouched_addresses,
        #[cfg(feature = "mfa")]
        a_stored_address_that_does_not_parse_is_a_corrupt_row,
        #[cfg(feature = "mfa")]
        a_registration_factor_needs_the_second_factor,
        #[cfg(feature = "mfa")]
        the_allowances_and_attempts_hold,
        #[cfg(feature = "mfa")]
        a_code_to_a_former_address_is_refused,
        #[cfg(feature = "mfa")]
        email_codes_answers_belong_to_their_sign_in,
        a_finished_review_goes_on_unrestricted,
        a_due_password_change_keeps_its_restriction,
        no_review_due_writes_nothing,
        a_proof_from_before_a_finish_signs_in_again,
        no_other_sign_in_while_the_review_is_due,
        #[cfg(feature = "mfa")]
        a_sign_in_opened_otherwise_stays_so,
        a_second_reset_moves_the_review_to_its_session,
        #[cfg(feature = "mfa")]
        a_reset_sign_in_waiting_for_its_code_stays_the_resets,
        a_temporary_password_ends_the_review,
    ],
    // The races, with row locks a second connection can see.
    servers: [
        an_account_renamed_meanwhile_gets_nothing,
        a_profile_wait_is_cancelled_at_the_deadline,
        a_session_version_moved_meanwhile_refuses,
        a_link_spent_meanwhile_rolls_back,
        two_confirmations_of_one_link_activate_once,
        a_concurrent_create_of_a_held_name_waits,
        registrations_with_one_taken_address_do_not_deadlock,
        password_sign_in_off_meanwhile_refuses,
        the_window_passing_meanwhile_refuses,
        two_confirmations_of_one_link_reset_once,
        two_finishes_of_one_review_finish_once,
        concurrent_renames_to_one_name_answer_taken,
        an_address_taken_during_the_confirmation_spends_the_link,
        a_held_owner_row_does_not_delay_a_request,
        a_held_account_delays_the_release_without_skipping,
        a_release_after_its_plain_read_removes_rows_written_meanwhile,
        the_upkeep_skips_a_claimed_name,
        a_release_waits_no_longer_than_the_deadline,
        a_creation_meeting_the_release_of_its_name_is_retryable,
        a_creation_meeting_an_administrators_lock_is_retryable,
    ],
}

#[path = "flows/access_review.rs"]
mod access_review;
#[path = "flows/activation.rs"]
mod activation;
#[path = "flows/activation_lifetime.rs"]
mod activation_lifetime;
#[path = "flows/admin.rs"]
mod admin;
#[path = "flows/admin_batch.rs"]
mod admin_batch;
#[path = "flows/connect.rs"]
mod connect;
#[cfg(feature = "mfa")]
mod cookie_support;
#[path = "flows/creation.rs"]
mod creation;
#[path = "flows/deletion.rs"]
mod deletion;
#[path = "flows/deletion_tables.rs"]
mod deletion_tables;
#[path = "flows/email_change.rs"]
mod email_change;
#[path = "flows/email_change_more.rs"]
mod email_change_more;
#[cfg(feature = "mfa")]
#[path = "flows/email_codes.rs"]
mod email_codes;
#[cfg(feature = "mfa")]
use cookie_support::{https, pending_header};
#[path = "flows/events.rs"]
mod events;
#[path = "flows/purge.rs"]
mod purge;
#[path = "flows/purge_reconcile.rs"]
mod purge_reconcile;
use events::every_event;
#[path = "flows/holds.rs"]
mod holds;
#[cfg(feature = "invitations")]
#[path = "flows/invitations.rs"]
mod invitations;
#[path = "flows/losses.rs"]
mod losses;
#[path = "flows/password.rs"]
mod password;
use password::client;
#[path = "flows/origins.rs"]
mod origins;
#[cfg(feature = "mfa")]
#[path = "flows/password_mfa.rs"]
mod password_mfa;
#[path = "flows/password_others.rs"]
mod password_others;
#[path = "flows/product_hooks.rs"]
mod product_hooks;
use product_hooks::REQUEST;
#[cfg(feature = "database-container-tests")]
#[path = "flows/races.rs"]
mod races;
#[cfg(feature = "database-container-tests")]
#[path = "flows/read_committed.rs"]
mod read_committed;
#[path = "flows/registration.rs"]
mod registration;
#[path = "flows/reset.rs"]
mod reset;
#[path = "flows/rows.rs"]
mod rows;
#[path = "flows/stack.rs"]
mod stack;
#[path = "flows/unactivated.rs"]
mod unactivated;
#[path = "flows/upkeep.rs"]
mod upkeep;
#[path = "flows/worker.rs"]
mod worker;
use worker::{Running, deliver, start};

#[cfg(feature = "database-container-tests")]
use access_review::two_finishes_of_one_review_finish_once;
use access_review::{
    a_due_password_change_keeps_its_restriction, a_finished_review_goes_on_unrestricted,
    a_proof_from_before_a_finish_signs_in_again, a_second_reset_moves_the_review_to_its_session,
    a_temporary_password_ends_the_review, no_other_sign_in_while_the_review_is_due,
    no_review_due_writes_nothing,
};
#[cfg(feature = "mfa")]
use access_review::{
    a_reset_sign_in_waiting_for_its_code_stays_the_resets, a_sign_in_opened_otherwise_stays_so,
};
use activation::{
    a_dead_link_checks_no_password, a_live_link_is_refused_for_a_changed_account,
    an_unparseable_username_cannot_activate, password_sign_in_off_activates_without_a_sign_in,
    the_activation_clears_the_allowance, the_activation_needs_the_password,
};
#[cfg(feature = "database-container-tests")]
use activation::{
    a_link_spent_meanwhile_rolls_back, a_session_version_moved_meanwhile_refuses,
    two_confirmations_of_one_link_activate_once,
};
use activation_lifetime::{
    a_window_change_applies_to_later_links, activation_links_end_with_the_window,
};
use admin::{
    a_rename_claims_the_name, a_required_password_change_signs_out_everywhere,
    a_temporary_password_ends_the_reset_links, a_temporary_password_keeps_the_standing,
    a_waiver_with_a_temporary_password_ends_a_due_review,
    activation_by_an_administrator_ends_the_window, an_administrator_waives_a_password_change,
    disabling_ends_the_reset_links, new_passwords_meet_the_policy_and_are_hashed_as_typed,
    removing_second_factors_ends_sessions, stored_passwords_outside_the_policy_still_sign_in,
    the_product_decides_and_the_actor_is_audited, the_validator_and_the_hash_agree,
};
#[cfg(feature = "database-container-tests")]
use admin_batch::concurrent_renames_to_one_name_answer_taken;
use admin_batch::{
    a_batch_is_applied_in_order, a_refused_batch_writes_nothing, the_checks_read_the_batch_so_far,
};
#[cfg(feature = "database-container-tests")]
use creation::{
    a_creation_meeting_an_administrators_lock_is_retryable,
    a_creation_meeting_the_release_of_its_name_is_retryable,
};
use creation::{
    a_refused_creation_writes_no_account, password_sign_in_off_refuses_a_creation,
    the_administrator_is_judged_and_audited, the_command_line_creates_an_assumed_account,
    the_product_chooses_the_recency_of_the_sign_in, the_product_decides_who_may_create,
};
use deletion::{
    a_deletion_leaves_nothing_that_reaches_the_account, a_kept_name_is_released_on_demand,
    ids_are_never_reused, nothing_deletes_or_hands_over_an_account_by_itself,
    the_purge_task_commits_with_the_deletion,
};
use email_change::{
    a_change_is_confirmed_in_the_accounts_session, a_new_address_needs_a_recent_sign_in,
    a_taken_address_answers_alike, an_address_taken_meanwhile_spends_the_link,
    only_the_accounts_session_confirms,
};
#[cfg(feature = "database-container-tests")]
use email_change::{
    a_held_owner_row_does_not_delay_a_request,
    an_address_taken_during_the_confirmation_spends_the_link,
};
use email_change_more::{
    a_reset_ends_a_pending_change, an_administrator_changes_the_address,
    the_policy_and_the_allowance_decide,
};
#[cfg(feature = "mfa")]
use email_codes::{
    a_code_signs_in_and_proves_an_assumed_address, a_code_to_a_former_address_is_refused,
    a_registration_factor_needs_the_second_factor,
    a_stored_address_that_does_not_parse_is_a_corrupt_row, codes_go_only_to_vouched_addresses,
    email_codes_answers_belong_to_their_sign_in, the_allowances_and_attempts_hold,
};
use holds::a_hold_answers_as_an_account_would;
#[cfg(feature = "database-container-tests")]
use holds::{
    a_concurrent_create_of_a_held_name_waits, registrations_with_one_taken_address_do_not_deadlock,
};
use losses::{
    a_declined_audit_still_mails, a_delivered_mail_wakes_the_outbox_consumer,
    a_dropped_worker_rolls_its_delivery_back, a_failing_audit_rolls_the_mail_back,
    a_failing_request_is_dropped_and_takes_nothing, a_mailed_link_writes_its_outbox_and_audit_rows,
    a_panicking_request_is_dropped_and_the_worker_goes_on,
    a_request_retried_once_mails_and_audits_once, a_second_reset_supersedes_the_unsent_first,
    forge_owns_the_key_and_the_recipient,
};
use password::{
    a_change_after_sessions_ended_is_refused, a_change_keeps_this_session_and_ends_the_rest,
    a_refused_change_writes_nothing, a_restricted_session_goes_on_unrestricted,
};
#[cfg(feature = "mfa")]
use password_mfa::{
    a_totp_account_changes_with_its_code, a_verifying_passkey_is_the_second_factor,
};
use password_others::{
    a_change_ends_every_other_way_in, a_stale_session_proves_itself_with_the_current_password,
};
use purge::{
    a_failing_batch_rolls_back_and_is_retried, a_fatal_batch_ends_the_purge_failed,
    a_purge_of_a_live_or_unknown_account_runs_no_batch,
    five_retryable_failures_end_the_purge_failed, the_purge_runs_the_products_batches_until_done,
};
use purge_reconcile::{
    a_canceled_purge_is_queued_again, a_failed_purge_is_retried_until_it_finishes,
    a_live_purge_is_not_duplicated, the_reconcile_is_bounded,
};
#[cfg(feature = "database-container-tests")]
use races::{
    a_profile_wait_is_cancelled_at_the_deadline, an_account_renamed_meanwhile_gets_nothing,
};
#[cfg(feature = "database-container-tests")]
use read_committed::a_release_after_its_plain_read_removes_rows_written_meanwhile;
use registration::{
    a_stopped_worker_still_registers_and_a_resend_mails, a_taken_address_answers_as_a_free_one,
    an_assumed_registration_mails_and_holds_nothing,
    an_assumed_registration_signs_in_with_its_first_factor,
    password_sign_in_off_refuses_every_registration, registration_mails_the_link_after_the_commit,
    taken_address_notices_have_their_own_allowance, the_registration_window_follows_the_policy,
};
#[cfg(feature = "external")]
use reset::an_unproven_reset_removes_the_external_identities;
use reset::{
    a_refused_reset_writes_only_its_audit, a_reset_past_the_window_is_refused,
    a_reset_proves_an_account_awaiting_activation, a_reset_sets_the_password,
    an_unproven_reset_removes_credentials, each_password_change_keeps_its_notice,
    links_issued_before_a_reset_die_with_it, password_sign_in_off_refuses_the_reset,
};
#[cfg(feature = "database-container-tests")]
use reset::{
    password_sign_in_off_meanwhile_refuses, the_window_passing_meanwhile_refuses,
    two_confirmations_of_one_link_reset_once,
};
use rows::{activation_rows, password_reset_rows, the_allowance_of_new_links_and_repeats};
#[cfg(feature = "database-container-tests")]
use unactivated::{
    a_held_account_delays_the_release_without_skipping,
    a_release_waits_no_longer_than_the_deadline, the_upkeep_skips_a_claimed_name,
};
use unactivated::{
    a_hold_taken_while_placeholders_go_survives, a_name_is_freed_alike_behind_a_backlog,
    a_referenced_account_is_skipped, a_store_error_ends_the_run,
    an_account_activated_meanwhile_stays, an_imported_account_is_never_removed,
    an_unactivated_account_is_removed_after_its_window,
    kept_and_failing_accounts_do_not_stall_the_removal, the_last_removal_keeps_setup_closed,
};
use upkeep::the_account_upkeep_removes_an_expired_registration;
