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
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use account_support::hold;
use aster_forge_audit::AuditLogCreate;
use aster_forge_auth::accounts::{Account, AccountStatus, AccountStore, DeletedAccount};
use aster_forge_auth::credentials::{
    CredentialVerifier, LoginBackoff, LoginBackoffPolicy, PasswordHashConcurrency,
    PasswordHashRuntime,
};
use aster_forge_auth::flows::{
    AccountEvent, AccountFlows, AccountHooks, AdminAction, AdminChange, AuditedAccount,
    DeferredMailWorker, DeliveryDeadline, FlowAudit, FlowMail, FlowPolicy, FlowStores, MailFlow,
    MailPolicy, PASSWORD_RESET, PasswordSignIn, RequestRefused, SecondFactors,
};
use aster_forge_auth::mfa::{MfaSecretKeys, MfaStore};
use aster_forge_auth::stage::Account as AccountStage;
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
    /// `admits_new_address_in` refuses every address.
    refuse_address: std::sync::atomic::AtomicBool,
    /// What `account_recovered_in` was told: the account, and whether its credentials went.
    recovered: Mutex<Vec<(AccountId, bool)>>,
    /// `may_administer_in` refuses every change.
    refuse_admin: std::sync::atomic::AtomicBool,
    /// `may_administer_in` refuses renames.
    refuse_rename: std::sync::atomic::AtomicBool,
    /// What `may_administer_in` was asked: the actor and the action.
    admin_asked: Mutex<Vec<(Option<AccountId>, AdminAction)>>,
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

    fn flow_mail(
        &self,
        mail: &FlowMail<'_>,
        _context: &&'static str,
    ) -> Result<MailOutboxCreate, HookFailed> {
        self.0.mail_attempts.fetch_add(1, Ordering::SeqCst);
        let failing = self.0.failing_mails.load(Ordering::SeqCst);
        if failing > 0 {
            self.0.failing_mails.store(failing - 1, Ordering::SeqCst);
            return Err(HookFailed { retryable: true });
        }
        let payload = match mail {
            FlowMail::Link(link) => serde_json::json!({
                "link": link.link().expose(),
                "expires_at": link.expires_at().timestamp(),
                "repeat": link.is_repeat(),
            }),
            FlowMail::AddressTaken(_)
            | FlowMail::PasswordChanged(_)
            | FlowMail::SecondFactorRemoved(_)
            | FlowMail::AddressInUse(_)
            | FlowMail::EmailChanged(_) => serde_json::json!({}),
        };
        let template_code = match mail {
            FlowMail::Link(link) => template(link.flow()),
            FlowMail::AddressTaken(_) => template(MailFlow::AddressTaken),
            FlowMail::PasswordChanged(_) => PASSWORD_CHANGED,
            FlowMail::SecondFactorRemoved(_) => SECOND_FACTOR_REMOVED,
            FlowMail::AddressInUse(_) => MailTemplateCode::new("address_in_use"),
            FlowMail::EmailChanged(_) => MailTemplateCode::new("email_changed"),
        };
        let stray = self.0.stray_row.load(Ordering::SeqCst);
        Ok(MailOutboxCreate {
            idempotency_key: if stray {
                IdempotencyKey::parse("product:password_reset").expect("key")
            } else {
                mail.idempotency_key().clone()
            },
            template_code,
            to_address: if stray {
                "attacker@example.com".to_owned()
            } else {
                mail.account().email().to_owned()
            },
            to_name: None,
            payload_json: payload.to_string().into(),
            // Forge decides the supersede of a flow's mail (#149): the hook's choice is overridden.
            supersede: MailSupersede::Never,
        })
    }

    fn flow_audit(
        &self,
        audit: &FlowAudit<'_>,
        context: &&'static str,
    ) -> Result<Option<AuditLogCreate>, HookFailed> {
        let failing = self.0.failing_audits.load(Ordering::SeqCst);
        if failing > 0 {
            self.0.failing_audits.store(failing - 1, Ordering::SeqCst);
            return Err(HookFailed { retryable: false });
        }
        if let (AccountEvent::Administered(action), AuditedAccount::Live(account)) =
            (audit.event(), audit.account())
        {
            self.0
                .audited_live
                .lock()
                .expect("audited")
                .push((action, account.status()));
        }
        if self.0.audit_off.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(AuditLogCreate {
            idempotency_key: audit.idempotency_key().clone(),
            // The administrator for an administrative change, else the account.
            user_id: audit.actor().unwrap_or(audit.account().id()).get(),
            action: audit.event().as_str().to_owned(),
            entity_type: "user".to_owned(),
            entity_id: Some(audit.account().id().get()),
            entity_name: None,
            details: None,
            ip_address: None,
            user_agent: Some((*context).to_owned()),
        }))
    }

    /// Refuses while `refuse_admin` is set.
    fn may_delete_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        actor: Option<AccountId>,
        _target: &Account,
    ) -> impl Future<Output = Result<bool, HookFailed>> + Send {
        self.0
            .admin_asked
            .lock()
            .expect("asked")
            .push((actor, AdminAction::Delete));
        std::future::ready(Ok(!self.0.refuse_admin.load(Ordering::SeqCst)))
    }

    /// Refuses while `refuse_admin` is set.
    fn may_release_name_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        actor: Option<AccountId>,
        _target: &DeletedAccount,
    ) -> impl Future<Output = Result<bool, HookFailed>> + Send {
        self.0
            .admin_asked
            .lock()
            .expect("asked")
            .push((actor, AdminAction::ReleaseName));
        std::future::ready(Ok(!self.0.refuse_admin.load(Ordering::SeqCst)))
    }

    /// Records what it was asked; refuses everything while `refuse_admin` is set.
    fn may_administer_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        actor: Option<AccountId>,
        _target: &Account,
        change: &AdminChange<'_>,
    ) -> impl Future<Output = Result<bool, HookFailed>> + Send {
        self.0
            .admin_asked
            .lock()
            .expect("asked")
            .push((actor, change.action()));
        let refused = self.0.refuse_admin.load(Ordering::SeqCst)
            || (matches!(change, AdminChange::Rename(_))
                && self.0.refuse_rename.load(Ordering::SeqCst));
        std::future::ready(Ok(!refused))
    }

    /// Refuses every new address while `refuse_address` is set.
    fn admits_new_address_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _account: &Account,
        _address: &NormalizedEmail,
    ) -> impl Future<Output = Result<bool, HookFailed>> + Send {
        std::future::ready(Ok(!self.0.refuse_address.load(Ordering::SeqCst)))
    }

    /// Records the recovered account.
    fn account_recovered_in(
        &self,
        _txn: &AuthTxn<'_, aster_forge_auth::stage::Identity>,
        account: &Account,
        credentials_removed: bool,
    ) -> impl Future<Output = Result<(), HookFailed>> + Send {
        self.0
            .recovered
            .lock()
            .expect("recovered")
            .push((account.id(), credentials_removed));
        std::future::ready(Ok(()))
    }

    /// Records the account: the test product has no credentials of its own.
    fn remove_credentials_in(
        &self,
        _txn: &AuthTxn<'_, aster_forge_auth::stage::Identity>,
        account: &Account,
    ) -> impl Future<Output = Result<(), HookFailed>> + Send {
        self.0
            .credentials_removed
            .lock()
            .expect("removed")
            .push(account.id());
        std::future::ready(Ok(()))
    }

    async fn account_deleted_in(
        &self,
        txn: &AuthTxn<'_, aster_forge_auth::stage::Identity>,
        account: &Account,
    ) -> Result<(), HookFailed> {
        self.0.deleted.lock().expect("deleted").push(account.id());
        if self.0.purge_table.load(Ordering::SeqCst) {
            txn.transaction()
                .execute_sql(&format!(
                    "INSERT INTO product_purge_tasks (account_id) VALUES ({})",
                    account.id().get()
                ))
                .await
                .map_err(|_| HookFailed { retryable: false })?;
        }
        if self.0.fail_deletion.load(Ordering::SeqCst) {
            return Err(HookFailed { retryable: false });
        }
        Ok(())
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
            return Err(HookFailed { retryable: false });
        }
        if self.0.keep.lock().expect("keep").contains(&account.id()) {
            txn.transaction()
                .execute_sql(&format!(
                    "UPDATE {ACCOUNTS_TABLE} SET must_change_password = NOT must_change_password \
                     WHERE id = {}",
                    account.id().get()
                ))
                .await
                .map_err(|_| HookFailed { retryable: false })?;
            return Ok(false);
        }
        self.0.removed.lock().expect("removed").push(account.id());
        Ok(true)
    }

    fn is_retryable(&self, error: &HookFailed) -> bool {
        error.retryable
    }
}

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

const EVENTS: [AccountEvent; 14] = [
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
    AccountEvent::EmailChangeRequested,
    AccountEvent::EmailChangeCancelled,
    AccountEvent::EmailChanged,
    AccountEvent::EmailChangeRefused,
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

/// The flows' stores of `ready`.
fn flow_stores(ready: &ForgeReady) -> FlowStores {
    FlowStores::connect(
        ready,
        aster_forge_auth::accounts::RegistrationWindow::secs::<3600>(),
        TokenKeys::derive(&master()),
        CooldownKey::derive(&master()),
        aster_forge_utils::id::RuntimeId::generate(),
        SecondFactors::Mfa(
            MfaStore::connect_with(ready, MfaSecretKeys::new(master())).expect("mfa store"),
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
                 'address_in_use', 'email_changed') \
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
            flow_stores(&self.ready),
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
    Box::pin(unactivated::a_refusing_trigger_is_skipped()).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_flows() {
    contract(Backend::Postgres).await;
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
    Box::pin(admin_batch::concurrent_renames_to_one_name_answer_taken(
        Backend::Postgres,
    ))
    .await;
    Box::pin(
        email_change::an_address_taken_during_the_confirmation_spends_the_link(Backend::Postgres),
    )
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
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_flows() {
    contract(Backend::MySql).await;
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
    Box::pin(admin_batch::concurrent_renames_to_one_name_answer_taken(
        Backend::MySql,
    ))
    .await;
    Box::pin(
        email_change::an_address_taken_during_the_confirmation_spends_the_link(Backend::MySql),
    )
    .await;
    Box::pin(unactivated::a_held_account_delays_the_release_without_skipping(Backend::MySql)).await;
    Box::pin(unactivated::the_upkeep_skips_a_claimed_name(Backend::MySql)).await;
    Box::pin(unactivated::a_release_waits_no_longer_than_the_deadline(
        Backend::MySql,
    ))
    .await;
}

#[path = "flows/activation.rs"]
mod activation;
#[path = "flows/admin.rs"]
mod admin;
#[path = "flows/admin_batch.rs"]
mod admin_batch;
#[path = "flows/deletion.rs"]
mod deletion;
#[path = "flows/deletion_tables.rs"]
mod deletion_tables;
#[path = "flows/email_change.rs"]
mod email_change;
#[path = "flows/email_change_more.rs"]
mod email_change_more;
#[path = "flows/holds.rs"]
mod holds;
#[path = "flows/losses.rs"]
mod losses;
#[path = "flows/password.rs"]
mod password;
#[path = "flows/password_others.rs"]
mod password_others;
#[cfg(feature = "database-container-tests")]
#[path = "flows/races.rs"]
mod races;
#[path = "flows/registration.rs"]
mod registration;
#[path = "flows/reset.rs"]
mod reset;
#[path = "flows/rows.rs"]
mod rows;
#[path = "flows/unactivated.rs"]
mod unactivated;
#[path = "flows/worker.rs"]
mod worker;
