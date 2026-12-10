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

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use account_support::hold;
use aster_forge_auth::accounts::{Account, AccountStore};
use aster_forge_auth::credentials::{
    CredentialVerifier, LoginBackoff, LoginBackoffPolicy, PasswordHashConcurrency,
    PasswordHashRuntime,
};
use aster_forge_auth::flows::{
    AccountEvent, AccountFlows, AccountHooks, DeferredMailWorker, FlowMail, FlowPolicy, FlowStores,
    MailFlow, MailPolicy, PASSWORD_RESET, PasswordSignIn, RequestRefused,
};
use aster_forge_auth::stage::{Account as AccountStage, Token};
use aster_forge_auth::verification::{
    Allowance, AllowanceCount, AllowanceWindow, CooldownKey, CooldownPeriod, CooldownStore,
    CooldownSubject, Lifetime, TokenKeys, TokenTtl, VerificationSubject,
};
use aster_forge_auth::{ACCOUNTS_TABLE, AccountId, AccountPublicId, AuthConnection, AuthTxn};
use aster_forge_cache::{CacheMetrics, MemoryCache};
use aster_forge_crypto::MasterKey;
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use aster_forge_utils::time::{ManualClock, TimeSource};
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

/// A mail the hooks were asked to send.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sent {
    flow: MailFlow,
    to: String,
    /// The link's secret; empty for the taken-address notice.
    link: String,
    /// When the link stops working; `None` for the notice.
    expires_at: Option<DateTime<Utc>>,
    repeat: bool,
}

/// What the product's hooks do, and what they saw.
#[derive(Default)]
struct Record {
    mails: Mutex<Vec<Sent>>,
    audits: Mutex<Vec<(AccountEvent, AccountId, &'static str)>>,
    no_profile: Mutex<HashSet<AccountId>>,
    not_admitted: Mutex<HashSet<AccountId>>,
    /// `send_mail_in` fails, retryably, this many more times.
    failing_mails: AtomicU32,
    mail_attempts: AtomicU32,
    panic_for: Mutex<Option<AccountId>>,
    profile_locks: AtomicU32,
    /// When set, `lock_profile_in` waits for a permit: holds deliveries.
    gate: Mutex<Option<Arc<Semaphore>>>,
    /// When set, `send_mail_in` waits for a permit: holds a delivery whose allowance and link are
    /// written but not committed.
    mail_gate: Mutex<Option<Arc<Semaphore>>>,
    mails_entered: AtomicU32,
    /// Accounts the product removed its rows of, as `remove_unactivated_in` was asked.
    removed: Mutex<Vec<AccountId>>,
    /// Accounts `remove_unactivated_in` keeps.
    keep: Mutex<HashSet<AccountId>>,
    /// Accounts `remove_unactivated_in` fails for.
    fail_removal: Mutex<HashSet<AccountId>>,
}

#[derive(Debug)]
struct HookFailed;

impl std::fmt::Display for HookFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the test hook failed")
    }
}

impl std::error::Error for HookFailed {}

#[derive(Clone, Default)]
struct Hooks(Arc<Record>);

impl AccountHooks for Hooks {
    type Error = HookFailed;
    type Profile = ();
    type Context = &'static str;

    async fn lock_profile_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
    ) -> Result<Option<()>, HookFailed> {
        self.0.profile_locks.fetch_add(1, Ordering::SeqCst);
        let gate = self.0.gate.lock().expect("gate").clone();
        if let Some(gate) = gate {
            let _permit = gate.acquire().await.expect("gate");
        }
        let panics = *self.0.panic_for.lock().expect("panic") == Some(account.id());
        assert!(!panics, "the product's hook panicked");
        let missing = self
            .0
            .no_profile
            .lock()
            .expect("profiles")
            .contains(&account.id());
        Ok((!missing).then_some(()))
    }

    fn admits_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
        _profile: &(),
        _flow: MailFlow,
    ) -> impl Future<Output = Result<bool, HookFailed>> + Send {
        let refused = self
            .0
            .not_admitted
            .lock()
            .expect("admission")
            .contains(&account.id());
        std::future::ready(Ok(!refused))
    }

    fn send_mail_in(
        &self,
        _txn: &AuthTxn<'_, Token>,
        mail: FlowMail<'_>,
    ) -> impl Future<Output = Result<(), HookFailed>> + Send {
        let sent = match mail {
            FlowMail::Link(mail) => Sent {
                flow: mail.flow(),
                to: mail.account().email().to_owned(),
                link: mail.link().expose().to_owned(),
                expires_at: Some(mail.expires_at()),
                repeat: mail.is_repeat(),
            },
            FlowMail::AddressTaken(account) => Sent {
                flow: MailFlow::AddressTaken,
                to: account.email().to_owned(),
                link: String::new(),
                expires_at: None,
                repeat: false,
            },
        };
        let record = Arc::clone(&self.0);
        let gate = record.mail_gate.lock().expect("gate").clone();
        async move {
            record.mails_entered.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = gate {
                let _permit = gate.acquire().await.expect("gate");
            }
            record.mail_attempts.fetch_add(1, Ordering::SeqCst);
            let failing = record.failing_mails.load(Ordering::SeqCst);
            if failing > 0 {
                record.failing_mails.store(failing - 1, Ordering::SeqCst);
                return Err(HookFailed);
            }
            record.mails.lock().expect("mails").push(sent);
            Ok(())
        }
    }

    fn record_in(
        &self,
        _txn: &AuthTxn<'_, Token>,
        account: &Account,
        event: AccountEvent,
        context: &&'static str,
    ) -> impl Future<Output = Result<(), HookFailed>> + Send {
        self.0
            .audits
            .lock()
            .expect("audits")
            .push((event, account.id(), *context));
        std::future::ready(Ok(()))
    }

    /// Removes nothing of its own (the test product has no rows); a kept account first writes to
    /// it, to show the rollback, and a failing one fails.
    async fn remove_unactivated_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
    ) -> Result<bool, HookFailed> {
        if self
            .0
            .fail_removal
            .lock()
            .expect("fail")
            .contains(&account.id())
        {
            return Err(HookFailed);
        }
        if self.0.keep.lock().expect("keep").contains(&account.id()) {
            txn.transaction()
                .execute_sql(&format!(
                    "UPDATE {ACCOUNTS_TABLE} SET must_change_password = NOT must_change_password \
                     WHERE id = {}",
                    account.id().get()
                ))
                .await
                .map_err(|_| HookFailed)?;
            return Ok(false);
        }
        self.0.removed.lock().expect("removed").push(account.id());
        Ok(true)
    }

    fn is_retryable(&self, _error: &HookFailed) -> bool {
        true
    }
}

impl Hooks {
    fn mails(&self) -> Vec<Sent> {
        self.0.mails.lock().expect("mails").clone()
    }

    fn audits(&self) -> Vec<(AccountEvent, AccountId, &'static str)> {
        self.0.audits.lock().expect("audits").clone()
    }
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
        allowance(&[(1, 3600), (3, 86_400)]),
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
    let backoff = LoginBackoff::new(
        Arc::new(MemoryCache::new(60, CacheMetrics::disabled())),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        LoginBackoffPolicy::default(),
        clock.clone() as Arc<dyn TimeSource>,
    );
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
            .extend(aster_forge_auth::verification::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock.clone() as Arc<dyn TimeSource>),
    )
    .await
    .expect("migrate")
}

/// The flows' stores of `ready`.
fn flow_stores(ready: &ForgeReady) -> FlowStores {
    FlowStores::connect(
        ready,
        aster_forge_auth::accounts::RegistrationWindow::secs::<3600>(),
        TokenKeys::derive(&master()),
        CooldownKey::derive(&master()),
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
}

async fn world(db: DatabaseConnection) -> World {
    let clock = Arc::new(ManualClock::new(at(T0)));
    let ready = ready_on(&db, &clock).await;
    World {
        credentials: verifier(&clock).await,
        accounts: AccountStore::connect_with(
            &ready,
            aster_forge_auth::accounts::RegistrationWindow::secs::<3600>(),
        )
        .expect("accounts"),
        cooldowns: CooldownStore::connect_with(&ready, CooldownKey::derive(&master()))
            .expect("cooldowns"),
        db,
        clock,
        ready,
        hooks: Hooks::default(),
    }
}

impl World {
    fn flows(&self) -> (AccountFlows<Hooks>, DeferredMailWorker<Hooks>) {
        self.flows_with(policy(PasswordSignIn::Enabled))
    }

    fn flows_with(&self, policy: FlowPolicy) -> (AccountFlows<Hooks>, DeferredMailWorker<Hooks>) {
        AccountFlows::new(
            flow_stores(&self.ready),
            self.credentials.clone(),
            self.hooks.clone(),
            policy,
        )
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
    registration::registration_mails_the_link_after_the_commit(backend).await;
    registration::a_stopped_worker_still_registers_and_a_resend_mails(backend).await;
    registration::an_assumed_account_has_no_activation_mail(backend).await;
    registration::a_taken_address_answers_as_a_free_one(backend).await;
    registration::taken_address_notices_have_their_own_allowance(backend).await;
    Box::pin(holds::a_hold_answers_as_an_account_would(backend)).await;
    activation::the_activation_needs_the_password(backend).await;
    activation::the_activation_clears_the_allowance(backend).await;
    activation::a_live_link_is_refused_for_a_changed_account(backend).await;
    activation::password_sign_in_off_activates_without_a_sign_in(backend).await;
    activation::a_dead_link_checks_no_password(backend).await;
    activation::an_unparseable_username_cannot_activate(backend).await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_flows() {
    // First: every later case delivers by draining the worker on shutdown.
    worker::the_worker_drains_on_shutdown().await;
    contract(Backend::Sqlite).await;
    worker::the_worker_refuses_until_it_runs_and_after_it_ends().await;
    worker::one_entry_per_waiting_address().await;
    worker::a_full_queue_answers_alike_and_warns_once().await;
    worker::malformed_input_is_refused().await;
    worker::the_request_path_does_no_store_work().await;
    worker::password_sign_in_off_refuses_resets_at_once().await;
    worker::a_queued_reset_is_dropped_once_password_sign_in_is_off().await;
    worker::refusals_log_once_per_episode().await;
    Box::pin(unactivated::a_refusing_trigger_is_skipped()).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_flows() {
    contract(Backend::Postgres).await;
    races::an_account_renamed_meanwhile_gets_nothing(Backend::Postgres).await;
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
    Box::pin(unactivated::a_held_account_delays_the_release_without_skipping(Backend::Postgres))
        .await;
    Box::pin(unactivated::the_upkeep_skips_a_claimed_name(
        Backend::Postgres,
    ))
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_flows() {
    contract(Backend::MySql).await;
    races::an_account_renamed_meanwhile_gets_nothing(Backend::MySql).await;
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
    Box::pin(unactivated::a_held_account_delays_the_release_without_skipping(Backend::MySql)).await;
    Box::pin(unactivated::the_upkeep_skips_a_claimed_name(Backend::MySql)).await;
}

#[path = "flows/activation.rs"]
mod activation;
#[path = "flows/holds.rs"]
mod holds;
#[path = "flows/losses.rs"]
mod losses;
#[cfg(feature = "database-container-tests")]
#[path = "flows/races.rs"]
mod races;
#[path = "flows/registration.rs"]
mod registration;
#[path = "flows/rows.rs"]
mod rows;
#[path = "flows/unactivated.rs"]
mod unactivated;
#[path = "flows/worker.rs"]
mod worker;
