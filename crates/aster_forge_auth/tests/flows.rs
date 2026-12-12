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
use aster_forge_auth::cookies::{CookieHeaders, CookieTransport};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use account_support::hold;
use aster_forge_audit::AuditLogCreate;
use aster_forge_auth::accounts::{Account, AccountStatus, AccountStore, AdminActor};
use aster_forge_auth::credentials::{
    CredentialVerifier, LoginBackoff, PasswordHashConcurrency, PasswordHashRuntime,
};
use aster_forge_auth::flows::{
    AccountFlows, AccountHooks, AdminRequest, AuditedAccount, DeferredMailWorker, DeliveryDeadline,
    EmailCodePolicy, FlowAudit, FlowMail, FlowPolicy, FlowStores, MailFlow, MailPolicy,
    PASSWORD_RESET, PasswordSignIn, RegistrationWindow, RequestRefused, SecondFactors,
};
use aster_forge_auth::mfa::{MfaSecretKeys, MfaStore};
use aster_forge_auth::stage::Account as AccountStage;
use aster_forge_auth::verification::{
    Allowance, AllowanceCount, AllowanceWindow, CodeAttempts, CodeDigits, CodePolicy, CooldownKey,
    CooldownPeriod, CooldownStore, CooldownSubject, Lifetime, TokenKeys, TokenTtl,
    VerificationSubject,
};
use aster_forge_auth::{ACCOUNTS_TABLE, AccountId, AccountPublicId, AuthConnection, AuthTxn};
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
    /// `account_deleted_in` records the purge task in `product_purge_tasks`.
    purge_table: std::sync::atomic::AtomicBool,
    /// `account_deleted_in` fails after recording the purge task.
    fail_deletion: std::sync::atomic::AtomicBool,
    /// The account each administrative audit named while live, with its status, for the
    /// deletion's audit.
    audited_live: Mutex<Vec<(AdminAction, AccountStatus)>>,
    /// The name each administrative audit of a deleted account named.
    audited_deleted: Mutex<Vec<(AdminAction, String)>>,
    /// What `account_created_in` was told: the account a provider created, and its display name.
    created: Mutex<Vec<(AccountId, Option<String>)>>,
    /// `email_code_factor_in` says email codes are a second factor of these accounts.
    email_codes: Mutex<HashSet<AccountId>>,
    /// `admits_new_address_in` refuses every address.
    refuse_address: std::sync::atomic::AtomicBool,
    /// What `account_recovered_in` was told: the account, and whether its credentials went.
    recovered: Mutex<Vec<(AccountId, bool)>>,
    /// `may_administer_in` refuses every request.
    refuse_admin: std::sync::atomic::AtomicBool,
    /// `may_administer_in` refuses renames.
    refuse_rename: std::sync::atomic::AtomicBool,
    /// What `may_administer_in` was asked: the actor and the action.
    admin_asked: Mutex<Vec<(AdminActor, AdminAction)>>,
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

const EVENTS: [AccountEvent; 19] = [
    AccountEvent::ResetMailed,
    AccountEvent::ActivationMailed,
    AccountEvent::AddressTakenNoticed,
    AccountEvent::Activated,
    AccountEvent::ActivationFailed,
    AccountEvent::ActivationRefused,
    AccountEvent::PasswordReset,
    AccountEvent::CredentialsRemoved,
    AccountEvent::ResetRefused,
    AccountEvent::PasswordChanged,
    AccountEvent::AccessReviewFinished,
    AccountEvent::EmailChangeRequested,
    AccountEvent::EmailChangeCancelled,
    AccountEvent::EmailChanged,
    AccountEvent::EmailChangeRefused,
    AccountEvent::EmailCodeSent,
    AccountEvent::CreatedThroughProvider,
    AccountEvent::ProvenThroughProvider,
    AccountEvent::IdentityLinked,
];

/// Every event, the administrative ones of each action included.
fn every_event() -> impl Iterator<Item = AccountEvent> {
    EVENTS
        .into_iter()
        .chain(AdminAction::ALL.into_iter().flat_map(|action| {
            [
                AccountEvent::Administered(action),
                AccountEvent::AdministrationRefused(action),
            ]
        }))
}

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
    let mail = || {
        MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            allowance(&[(1, 3600)]),
            allowance(&[(2, 86_400)]),
        )
    };
    FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        password_sign_in,
        mail(),
        mail(),
        mail(),
        email_codes(),
        allowance(&[(1, 3600), (3, 86_400)]),
    )
    .with_registration_window(REGISTRATION_WINDOW)
}

/// The tests' registration window: an hour, as long as their links live.
const REGISTRATION_WINDOW: RegistrationWindow = RegistrationWindow::secs::<3600>();

/// Six-digit email codes of three attempts for ten minutes, one a minute per account and address.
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
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new()
            .extend(aster_forge_auth::accounts::migrations())
            .extend(aster_forge_auth::verification::migrations())
            .extend(aster_forge_auth::mfa::migrations())
            .extend(aster_forge_mail::migrations())
            .extend(aster_forge_audit::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock.clone() as Arc<dyn TimeSource>),
    )
    .await
    .expect("migrate")
}

/// The flows' stores of `ready`, migrated on `db`; the audit store's writer handles are `db` too.
fn flow_stores(ready: &ForgeReady, db: &DatabaseConnection) -> FlowStores {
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
        SecondFactors::Mfa(
            MfaStore::connect(ready, MfaSecretKeys::new(master())).expect("mfa store"),
        ),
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
}

async fn world(db: DatabaseConnection) -> World {
    let clock = Arc::new(ManualClock::new(at(T0)));
    let ready = ready_on(&db, &clock).await;
    World {
        credentials: verifier(&clock).await,
        accounts: AccountStore::connect(&ready, ()).expect("accounts"),
        cooldowns: CooldownStore::connect(&ready, CooldownKey::derive(&master()))
            .expect("cooldowns"),
        db,
        clock,
        ready,
        hooks: Hooks::default(),
        mail_wakeup: TaskWakeup::default(),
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
                 'address_in_use', 'email_changed', 'email_code') \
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
                    link: payload["link"].as_str().unwrap_or_default().to_owned(),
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
            flow_stores(&self.ready, &self.db),
            self.credentials.clone(),
            self.hooks.clone(),
            policy,
            self.mail_wakeup.clone(),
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

/// A running worker and the signal that ends it.
struct Running {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

fn start(worker: DeferredMailWorker<Hooks>) -> Running {
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(worker.run(async move {
        let _ = stopped.await;
    }));
    Running { stop, task }
}

impl Running {
    /// Shuts the worker down and waits until it delivered every waiting request.
    async fn drain(self) {
        let _ = self.stop.send(());
        self.task.await.expect("the worker ends");
    }
}

/// Runs `requests` (flow, identifier) through a fresh worker and waits until it delivered them.
async fn deliver(world: &World, requests: &[(MailFlow, &str)]) {
    let (flows, worker) = world.flows();
    let running = start(worker);
    for (flow, identifier) in requests {
        let queued = match flow {
            MailFlow::PasswordReset => flows.request_password_reset(identifier, "request"),
            MailFlow::Activation => flows.request_activation(identifier, "request"),
            MailFlow::AddressTaken => panic!("a notice is queued by a registration"),
            MailFlow::EmailChange => panic!("an email change is asked for in a session"),
        };
        queued.expect("queued");
    }
    running.drain().await;
}

// --- Backends -----------------------------------------------------------------------------------

async fn contract(backend: Backend) {
    rows::password_reset_rows(backend).await;
    rows::activation_rows(backend).await;
    rows::the_allowance_of_new_links_and_repeats(backend).await;
    losses::a_failing_request_is_dropped_and_takes_nothing(backend).await;
    losses::a_panicking_request_is_dropped_and_the_worker_goes_on(backend).await;
    losses::a_request_retried_once_mails_and_audits_once(backend).await;
    losses::a_dropped_worker_rolls_its_delivery_back(backend).await;
    losses::a_failing_audit_rolls_the_mail_back(backend).await;
    losses::a_mailed_link_writes_its_outbox_and_audit_rows(backend).await;
    losses::a_declined_audit_still_mails(backend).await;
    losses::forge_owns_the_key_and_the_recipient(backend).await;
    losses::a_second_reset_supersedes_the_unsent_first(backend).await;
    losses::a_delivered_mail_wakes_the_outbox_consumer(backend).await;
    Box::pin(registration::registration_mails_the_link_after_the_commit(
        backend,
    ))
    .await;
    Box::pin(registration::a_stopped_worker_still_registers_and_a_resend_mails(backend)).await;
    Box::pin(registration::an_assumed_registration_mails_and_holds_nothing(backend)).await;
    Box::pin(registration::an_assumed_registration_signs_in_with_its_first_factor(backend)).await;
    Box::pin(registration::password_sign_in_off_refuses_every_registration(backend)).await;
    Box::pin(registration::the_registration_window_follows_the_policy(
        backend,
    ))
    .await;
    Box::pin(registration::a_taken_address_answers_as_a_free_one(backend)).await;
    Box::pin(registration::taken_address_notices_have_their_own_allowance(backend)).await;
    Box::pin(holds::a_hold_answers_as_an_account_would(backend)).await;
    activation::the_activation_needs_the_password(backend).await;
    activation::the_activation_clears_the_allowance(backend).await;
    activation::a_live_link_is_refused_for_a_changed_account(backend).await;
    activation::password_sign_in_off_activates_without_a_sign_in(backend).await;
    activation::a_dead_link_checks_no_password(backend).await;
    activation::an_unparseable_username_cannot_activate(backend).await;
    reset::a_reset_sets_the_password(backend).await;
    Box::pin(reset::each_password_change_keeps_its_notice(backend)).await;
    reset::an_unproven_reset_removes_credentials(backend).await;
    reset::a_refused_reset_writes_only_its_audit(backend).await;
    reset::links_issued_before_a_reset_die_with_it(backend).await;
    reset::password_sign_in_off_refuses_the_reset(backend).await;
    reset::a_reset_proves_an_account_awaiting_activation(backend).await;
    Box::pin(admin::a_required_password_change_signs_out_everywhere(
        backend,
    ))
    .await;
    Box::pin(admin::a_temporary_password_ends_the_reset_links(backend)).await;
    Box::pin(admin::a_temporary_password_keeps_the_standing(backend)).await;
    Box::pin(admin::disabling_ends_the_reset_links(backend)).await;
    Box::pin(admin::activation_by_an_administrator_ends_the_window(
        backend,
    ))
    .await;
    Box::pin(admin::removing_second_factors_ends_sessions(backend)).await;
    Box::pin(admin::a_rename_claims_the_name(backend)).await;
    Box::pin(admin::the_product_decides_and_the_actor_is_audited(backend)).await;
    Box::pin(admin::an_over_long_temporary_password_is_refused(backend)).await;
    Box::pin(admin_batch::a_batch_is_applied_in_order(backend)).await;
    Box::pin(admin_batch::a_refused_batch_writes_nothing(backend)).await;
    Box::pin(admin_batch::the_checks_read_the_batch_so_far(backend)).await;
    Box::pin(deletion::a_deletion_leaves_nothing_that_reaches_the_account(backend)).await;
    Box::pin(deletion::the_purge_task_commits_with_the_deletion(backend)).await;
    Box::pin(deletion::a_kept_name_is_released_on_demand(backend)).await;
    Box::pin(deletion::nothing_deletes_or_hands_over_an_account_by_itself(backend)).await;
    Box::pin(deletion::ids_are_never_reused(backend)).await;
    Box::pin(password::a_change_keeps_this_session_and_ends_the_rest(
        backend,
    ))
    .await;
    Box::pin(password::a_restricted_session_goes_on_unrestricted(backend)).await;
    Box::pin(password::a_refused_change_writes_nothing(backend)).await;
    Box::pin(password::a_change_after_sessions_ended_is_refused(backend)).await;
    Box::pin(password_others::a_change_ends_every_other_way_in(backend)).await;
    Box::pin(password_others::a_stale_session_spends_no_backoff(backend)).await;
    reset::a_reset_past_the_window_is_refused(backend).await;
    Box::pin(unactivated::an_unactivated_account_is_removed_after_its_window(backend)).await;
    Box::pin(unactivated::activation_links_end_with_the_window(backend)).await;
    Box::pin(unactivated::an_account_activated_meanwhile_stays(backend)).await;
    Box::pin(unactivated::a_referenced_account_is_skipped(backend)).await;
    Box::pin(unactivated::kept_and_failing_accounts_do_not_stall_the_removal(backend)).await;
    Box::pin(unactivated::an_imported_account_is_never_removed(backend)).await;
    Box::pin(unactivated::a_store_error_ends_the_run(backend)).await;
    Box::pin(unactivated::the_last_removal_keeps_setup_closed(backend)).await;
    Box::pin(unactivated::a_name_is_freed_alike_behind_a_backlog(backend)).await;
    Box::pin(unactivated::a_hold_taken_while_placeholders_go_survives(
        backend,
    ))
    .await;
}

/// One in-memory `SQLite` database.
async fn memory_db() -> DatabaseConnection {
    let mut options = sea_orm::ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    sea_orm::Database::connect(options).await.expect("sqlite")
}

/// `FlowStores::connect` checks the audit tables on its own `ready` (#606 review): a product
/// that did not extend the audit migrations is refused at startup, naming the audit domain,
/// even with an audit store connected elsewhere.
#[tokio::test]
async fn connect_refuses_a_ready_without_the_audit_tables() {
    let clock = Arc::new(ManualClock::new(at(T0)));
    let audited = memory_db().await;
    let audit = aster_forge_audit::AuditLogStore::connect(
        &ready_on(&audited, &clock).await,
        aster_forge_db::DbHandles::single(audited.clone()),
    )
    .expect("audit store");
    let unaudited = memory_db().await;
    let ready = run_product_migrations::<NoProduct>(
        &unaudited,
        ForgeMigrations::new()
            .extend(aster_forge_auth::accounts::migrations())
            .extend(aster_forge_auth::verification::migrations())
            .extend(aster_forge_mail::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock.clone() as Arc<dyn TimeSource>),
    )
    .await
    .expect("migrate");

    let Err(refused) = FlowStores::connect(
        &ready,
        TokenKeys::derive(&master()),
        CooldownKey::derive(&master()),
        aster_forge_utils::id::RuntimeId::generate(),
        &audit,
        SecondFactors::None(
            aster_forge_auth::sign_in::NoSecondFactors::connect(&ready)
                .await
                .expect("no second factors"),
        ),
    ) else {
        panic!("a ready without the audit tables is refused");
    };
    assert_eq!(refused.domain(), &aster_forge_audit::DOMAIN);
}

/// The address flows' part of the contract: the email change and email codes. Called beside
/// [`contract`], not from it: one more level of nested polls overflows the test thread's stack
/// on `MySQL` in a debug build.
async fn email_contract(backend: Backend) {
    Box::pin(email_change::a_change_is_confirmed_in_the_accounts_session(
        backend,
    ))
    .await;
    Box::pin(email_change::a_taken_address_answers_alike(backend)).await;
    Box::pin(email_change::a_new_address_needs_a_recent_sign_in(backend)).await;
    Box::pin(email_change::only_the_accounts_session_confirms(backend)).await;
    Box::pin(email_change::an_address_taken_meanwhile_spends_the_link(
        backend,
    ))
    .await;
    Box::pin(email_change_more::the_policy_and_the_allowance_decide(
        backend,
    ))
    .await;
    Box::pin(email_change_more::a_reset_ends_a_pending_change(backend)).await;
    Box::pin(email_change_more::an_administrator_changes_the_address(
        backend,
    ))
    .await;
    Box::pin(email_codes::a_code_signs_in_and_proves_an_assumed_address(
        backend,
    ))
    .await;
    Box::pin(email_codes::codes_go_only_to_vouched_addresses(backend)).await;
    Box::pin(email_codes::a_registration_factor_needs_the_second_factor(
        backend,
    ))
    .await;
    Box::pin(email_codes::the_allowances_and_attempts_hold(backend)).await;
    Box::pin(email_codes::a_code_to_a_former_address_is_refused(backend)).await;
    Box::pin(email_codes::email_codes_answers_belong_to_their_sign_in(
        backend,
    ))
    .await;
}

/// The access review's part of the contract (#689). Called beside [`contract`], not from it,
/// as [`email_contract`] is: one more level of nested polls overflows the test thread's stack on
/// `PostgreSQL` in a debug build.
async fn access_review_contract(backend: Backend) {
    Box::pin(access_review::a_finished_review_goes_on_unrestricted(
        backend,
    ))
    .await;
    Box::pin(access_review::a_due_password_change_keeps_its_restriction(
        backend,
    ))
    .await;
    Box::pin(access_review::no_review_due_writes_nothing(backend)).await;
    Box::pin(access_review::a_proof_from_before_a_finish_signs_in_again(
        backend,
    ))
    .await;
    Box::pin(access_review::no_other_sign_in_while_the_review_is_due(
        backend,
    ))
    .await;
    Box::pin(access_review::a_sign_in_opened_otherwise_stays_so(backend)).await;
    Box::pin(access_review::a_second_reset_moves_the_review_to_its_session(backend)).await;
    Box::pin(access_review::a_reset_sign_in_waiting_for_its_code_stays_the_resets(backend)).await;
    Box::pin(access_review::a_temporary_password_ends_the_review(backend)).await;
}

/// The flows' futures fit the stack budget (`flows/stack.rs`).
#[tokio::test]
async fn sqlite_stack_budget() {
    Box::pin(stack::the_flow_futures_fit_the_stack_budget()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_flows() {
    // First: every later case delivers by draining the worker on shutdown.
    worker::the_worker_drains_on_shutdown().await;
    contract(Backend::Sqlite).await;
    creation::cases(Backend::Sqlite).await;
    admin::an_administrator_waives_a_password_change(Backend::Sqlite).await;
    admin::a_waiver_with_a_temporary_password_ends_a_due_review(Backend::Sqlite).await;
    email_contract(Backend::Sqlite).await;
    access_review_contract(Backend::Sqlite).await;
    worker::the_worker_refuses_until_it_runs_and_after_it_ends().await;
    worker::one_entry_per_waiting_address().await;
    worker::a_full_queue_answers_alike_and_warns_once().await;
    worker::malformed_input_is_refused().await;
    worker::the_request_path_does_no_store_work().await;
    worker::password_sign_in_off_refuses_resets_at_once().await;
    worker::a_queued_reset_is_dropped_once_password_sign_in_is_off().await;
    worker::refusals_log_once_per_episode().await;
    losses::a_delivery_past_the_deadline_is_rolled_back().await;
    Box::pin(unactivated::a_refusing_trigger_is_skipped()).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_flows() {
    contract(Backend::Postgres).await;
    creation::cases(Backend::Postgres).await;
    email_contract(Backend::Postgres).await;
    access_review_contract(Backend::Postgres).await;
    races::an_account_renamed_meanwhile_gets_nothing(Backend::Postgres).await;
    races::a_profile_wait_is_cancelled_at_the_deadline(Backend::Postgres).await;
    activation::a_session_version_moved_meanwhile_refuses(Backend::Postgres).await;
    activation::a_link_spent_meanwhile_rolls_back(Backend::Postgres).await;
    activation::two_confirmations_of_one_link_activate_once(Backend::Postgres).await;
    Box::pin(holds::a_concurrent_create_of_a_held_name_waits(
        Backend::Postgres,
    ))
    .await;
    Box::pin(holds::registrations_with_one_taken_address_do_not_deadlock(
        Backend::Postgres,
    ))
    .await;
    reset::password_sign_in_off_meanwhile_refuses(Backend::Postgres).await;
    reset::the_window_passing_meanwhile_refuses(Backend::Postgres).await;
    reset::two_confirmations_of_one_link_reset_once(Backend::Postgres).await;
    Box::pin(access_review::two_finishes_of_one_review_finish_once(
        Backend::Postgres,
    ))
    .await;
    Box::pin(admin_batch::concurrent_renames_to_one_name_answer_taken(
        Backend::Postgres,
    ))
    .await;
    Box::pin(
        email_change::an_address_taken_during_the_confirmation_spends_the_link(Backend::Postgres),
    )
    .await;
    Box::pin(email_change::a_held_owner_row_does_not_delay_a_request(
        Backend::Postgres,
    ))
    .await;
    Box::pin(unactivated::a_held_account_delays_the_release_without_skipping(Backend::Postgres))
        .await;
    Box::pin(unactivated::the_upkeep_skips_a_claimed_name(
        Backend::Postgres,
    ))
    .await;
    Box::pin(unactivated::a_release_waits_no_longer_than_the_deadline(
        Backend::Postgres,
    ))
    .await;
    admin::an_administrator_waives_a_password_change(Backend::Postgres).await;
    admin::a_waiver_with_a_temporary_password_ends_a_due_review(Backend::Postgres).await;
    Box::pin(creation::a_creation_meeting_the_release_of_its_name_is_retryable(Backend::Postgres))
        .await;
    Box::pin(creation::a_creation_meeting_an_administrators_lock_is_retryable(Backend::Postgres))
        .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_flows() {
    contract(Backend::MySql).await;
    creation::cases(Backend::MySql).await;
    email_contract(Backend::MySql).await;
    access_review_contract(Backend::MySql).await;
    races::an_account_renamed_meanwhile_gets_nothing(Backend::MySql).await;
    races::a_profile_wait_is_cancelled_at_the_deadline(Backend::MySql).await;
    activation::a_session_version_moved_meanwhile_refuses(Backend::MySql).await;
    activation::a_link_spent_meanwhile_rolls_back(Backend::MySql).await;
    activation::two_confirmations_of_one_link_activate_once(Backend::MySql).await;
    Box::pin(holds::a_concurrent_create_of_a_held_name_waits(
        Backend::MySql,
    ))
    .await;
    Box::pin(holds::registrations_with_one_taken_address_do_not_deadlock(
        Backend::MySql,
    ))
    .await;
    reset::password_sign_in_off_meanwhile_refuses(Backend::MySql).await;
    reset::the_window_passing_meanwhile_refuses(Backend::MySql).await;
    reset::two_confirmations_of_one_link_reset_once(Backend::MySql).await;
    Box::pin(access_review::two_finishes_of_one_review_finish_once(
        Backend::MySql,
    ))
    .await;
    Box::pin(admin_batch::concurrent_renames_to_one_name_answer_taken(
        Backend::MySql,
    ))
    .await;
    Box::pin(
        email_change::an_address_taken_during_the_confirmation_spends_the_link(Backend::MySql),
    )
    .await;
    Box::pin(email_change::a_held_owner_row_does_not_delay_a_request(
        Backend::MySql,
    ))
    .await;
    Box::pin(unactivated::a_held_account_delays_the_release_without_skipping(Backend::MySql)).await;
    Box::pin(unactivated::the_upkeep_skips_a_claimed_name(Backend::MySql)).await;
    Box::pin(unactivated::a_release_waits_no_longer_than_the_deadline(
        Backend::MySql,
    ))
    .await;
    admin::an_administrator_waives_a_password_change(Backend::MySql).await;
    admin::a_waiver_with_a_temporary_password_ends_a_due_review(Backend::MySql).await;
    Box::pin(creation::a_creation_meeting_the_release_of_its_name_is_retryable(Backend::MySql))
        .await;
    Box::pin(creation::a_creation_meeting_an_administrators_lock_is_retryable(Backend::MySql))
        .await;
}

#[path = "flows/access_review.rs"]
mod access_review;
#[path = "flows/activation.rs"]
mod activation;
#[path = "flows/admin.rs"]
mod admin;
#[path = "flows/admin_batch.rs"]
mod admin_batch;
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
#[path = "flows/email_codes.rs"]
mod email_codes;
#[path = "flows/holds.rs"]
mod holds;
#[path = "flows/losses.rs"]
mod losses;
#[path = "flows/password.rs"]
mod password;
use password::client;
#[path = "flows/password_others.rs"]
mod password_others;
#[path = "flows/product_hooks.rs"]
mod product_hooks;
#[cfg(feature = "database-container-tests")]
#[path = "flows/races.rs"]
mod races;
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
#[path = "flows/worker.rs"]
mod worker;

/// The pending sign-in token `cookie` carries, as the browser keeps it.
fn token_of(pending: &aster_forge_auth::sessions::PendingToken) -> String {
    let set = CookieTransport::Https.render(&pending.cookie());
    let pair = set.as_str().split(';').next().unwrap_or_default();
    pair.split_once('=')
        .map(|(_, token)| token.to_owned())
        .unwrap_or_default()
}

/// A request's `Cookie` header carrying the pending sign-in token `token`.
fn pending_header(token: &str) -> String {
    format!("__Host-aster-forge-pending-sign-in-test={token}")
}
