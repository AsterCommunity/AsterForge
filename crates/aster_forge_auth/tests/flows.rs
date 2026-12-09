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
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use account_support::hold;
use aster_forge_audit::AuditLogCreate;
use aster_forge_auth::accounts::{Account, AccountStore};
use aster_forge_auth::flows::{
    AccountFlows, AccountHooks, DeferredMailWorker, DeliveryDeadline, FlowPolicy, FlowStores,
    LinkAudit, LinkMail, MailFlow, MailPolicy, PASSWORD_RESET, PasswordSignIn, RequestRefused,
};
use aster_forge_auth::stage::Account as AccountStage;
use aster_forge_auth::verification::{
    Allowance, AllowanceCount, AllowanceWindow, CooldownKey, CooldownPeriod, CooldownStore,
    CooldownSubject, Lifetime, TokenKeys, TokenTtl, VerificationSubject,
};
use aster_forge_auth::{ACCOUNTS_TABLE, AccountId, AccountPublicId, AuthConnection, AuthTxn};
use aster_forge_crypto::MasterKey;
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use aster_forge_mail::{MailOutboxCreate, MailTemplateCode};
use aster_forge_utils::idempotency_key::IdempotencyKey;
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

/// A link mail in the outbox.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sent {
    flow: MailFlow,
    to: String,
    link: String,
    repeat: bool,
}

/// What the product's hooks do, and what they saw.
#[derive(Default)]
struct Record {
    no_profile: Mutex<HashSet<AccountId>>,
    not_admitted: Mutex<HashSet<AccountId>>,
    /// `link_mail` fails, retryably, this many more times.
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
    /// `link_audit` fails, not retryably, this many more times.
    failing_audits: AtomicU32,
    /// `link_mail` composes another address and a key of its own (a product bug).
    stray_row: std::sync::atomic::AtomicBool,
    /// The product's audit scope declines every entry (audit off): `link_audit` returns `None`.
    audit_off: std::sync::atomic::AtomicBool,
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

impl AccountHooks for Hooks {
    type Error = HookFailed;
    type Profile = ();
    type Context = &'static str;

    async fn lock_profile_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
    ) -> Result<Option<()>, HookFailed> {
        self.0.profile_locks.fetch_add(1, Ordering::SeqCst);
        if self.0.profile_row_lock.load(Ordering::SeqCst) {
            txn.transaction()
                .execute_sql(&format!(
                    "SELECT id FROM product_profiles WHERE id = {} FOR UPDATE",
                    account.id().get()
                ))
                .await
                .map_err(|_| HookFailed { retryable: false })?;
        }
        let gate = self.0.gate.lock().expect("gate").clone();
        if let Some(gate) = gate {
            let _permit = gate.acquire().await.expect("gate");
        }
        let sleep = *self.0.profile_sleep.lock().expect("sleep");
        if let Some(sleep) = sleep {
            tokio::time::sleep(sleep).await;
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

    async fn admits_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
        _profile: &(),
        _flow: MailFlow,
    ) -> Result<bool, HookFailed> {
        self.0.admissions_entered.fetch_add(1, Ordering::SeqCst);
        let gate = self.0.admission_gate.lock().expect("gate").clone();
        if let Some(gate) = gate {
            let _permit = gate.acquire().await.expect("gate");
        }
        let refused = self
            .0
            .not_admitted
            .lock()
            .expect("admission")
            .contains(&account.id());
        Ok(!refused)
    }

    fn link_mail(
        &self,
        mail: &LinkMail<'_>,
        _context: &&'static str,
    ) -> Result<MailOutboxCreate, HookFailed> {
        self.0.mail_attempts.fetch_add(1, Ordering::SeqCst);
        let failing = self.0.failing_mails.load(Ordering::SeqCst);
        if failing > 0 {
            self.0.failing_mails.store(failing - 1, Ordering::SeqCst);
            return Err(HookFailed { retryable: true });
        }
        if self.0.stray_row.load(Ordering::SeqCst) {
            return Ok(MailOutboxCreate {
                idempotency_key: IdempotencyKey::parse("product:password_reset").expect("key"),
                template_code: template(mail.flow()),
                to_address: "attacker@example.com".to_owned(),
                to_name: None,
                payload_json: serde_json::json!({
                    "link": mail.link().expose(),
                    "repeat": mail.is_repeat(),
                })
                .to_string()
                .into(),
            });
        }
        Ok(MailOutboxCreate {
            idempotency_key: mail.idempotency_key().clone(),
            template_code: template(mail.flow()),
            to_address: mail.account().email().to_owned(),
            to_name: None,
            payload_json: serde_json::json!({
                "link": mail.link().expose(),
                "repeat": mail.is_repeat(),
            })
            .to_string()
            .into(),
        })
    }

    fn link_audit(
        &self,
        audit: &LinkAudit<'_>,
        context: &&'static str,
    ) -> Result<Option<AuditLogCreate>, HookFailed> {
        let failing = self.0.failing_audits.load(Ordering::SeqCst);
        if failing > 0 {
            self.0.failing_audits.store(failing - 1, Ordering::SeqCst);
            return Err(HookFailed { retryable: false });
        }
        if self.0.audit_off.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(AuditLogCreate {
            idempotency_key: audit.idempotency_key().clone(),
            user_id: audit.account().id().get(),
            action: action(audit.flow()).to_owned(),
            entity_type: "user".to_owned(),
            entity_id: Some(audit.account().id().get()),
            entity_name: None,
            details: None,
            ip_address: None,
            user_agent: Some((*context).to_owned()),
        }))
    }

    fn is_retryable(&self, error: &HookFailed) -> bool {
        error.retryable
    }
}

/// The template of `flow`'s mail.
const fn template(flow: MailFlow) -> MailTemplateCode {
    match flow {
        MailFlow::PasswordReset => MailTemplateCode::new("password_reset"),
        MailFlow::Activation => MailTemplateCode::new("activation"),
    }
}

/// The audit action of `flow`'s mail.
const fn action(flow: MailFlow) -> &'static str {
    match flow {
        MailFlow::PasswordReset => "password_reset_mailed",
        MailFlow::Activation => "activation_mailed",
    }
}

const FLOWS: [MailFlow; 2] = [MailFlow::PasswordReset, MailFlow::Activation];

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
    )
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
            .extend(aster_forge_mail::migrations())
            .extend(aster_forge_audit::migrations()),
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
        TokenKeys::derive(&master()),
        CooldownKey::derive(&master()),
        aster_forge_utils::id::RuntimeId::generate(),
    )
    .expect("stores")
}

struct World {
    db: DatabaseConnection,
    clock: Arc<ManualClock>,
    ready: ForgeReady,
    accounts: AccountStore,
    cooldowns: CooldownStore,
    hooks: Hooks,
}

async fn world(db: DatabaseConnection) -> World {
    let clock = Arc::new(ManualClock::new(at(T0)));
    let ready = ready_on(&db, &clock).await;
    World {
        accounts: AccountStore::connect(&ready).expect("accounts"),
        cooldowns: CooldownStore::connect_with(&ready, CooldownKey::derive(&master()))
            .expect("cooldowns"),
        db,
        clock,
        ready,
        hooks: Hooks::default(),
    }
}

impl World {
    /// The link mails in the outbox, oldest first.
    async fn mails(&self) -> Vec<Sent> {
        self.db
            .query_all_raw(Statement::from_string(
                self.db.get_database_backend(),
                "SELECT template_code, to_address, payload_json FROM aster_forge_mail_outbox \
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
                        .expect("a link template"),
                    to: text(1),
                    link: payload["link"].as_str().expect("link").to_owned(),
                    repeat: payload["repeat"].as_bool().expect("repeat"),
                }
            })
            .collect()
    }

    /// The link audits (flow, account, request context), oldest first.
    async fn audits(&self) -> Vec<(MailFlow, AccountId, String)> {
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
                    FLOWS
                        .into_iter()
                        .find(|flow| action(*flow) == action_name)
                        .expect("a link audit"),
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
        AccountFlows::new(flow_stores(&self.ready), self.hooks.clone(), policy)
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
    losses::a_delivery_past_the_deadline_is_rolled_back().await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_flows() {
    contract(Backend::Postgres).await;
    races::an_account_renamed_meanwhile_gets_nothing(Backend::Postgres).await;
    races::a_profile_wait_is_cancelled_at_the_deadline(Backend::Postgres).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_flows() {
    contract(Backend::MySql).await;
    races::an_account_renamed_meanwhile_gets_nothing(Backend::MySql).await;
    races::a_profile_wait_is_cancelled_at_the_deadline(Backend::MySql).await;
}

#[path = "flows/losses.rs"]
mod losses;
#[cfg(feature = "database-container-tests")]
#[path = "flows/races.rs"]
mod races;
#[path = "flows/rows.rs"]
mod rows;
#[path = "flows/worker.rs"]
mod worker;
