//! A test product without email codes, for the second-factor tests of TOTP and recovery codes:
//! its `email_code_factor_in` answers `false`, so the step goes through
//! `AccountFlows::email_codes_in` exactly as a product's does. The tests run no account flow:
//! every other hook refuses (no profile, not admitted, may not), and composing a mail or an audit
//! entry is unreachable.

use aster_forge_auth::accounts::lifecycle::{ExpiredRegistration, Permission};
use std::sync::Arc;

use aster_forge_audit::AuditLogCreate;
use aster_forge_auth::accounts::{Account, AdminActor, DeletedAccount};
use aster_forge_auth::credentials::{
    CredentialVerifier, LoginBackoff, PasswordHashConcurrency, PasswordHashRuntime,
};
use aster_forge_auth::flows::{
    AccountFlows, AccountHooks, AdminRequest, EmailCodePolicy, FlowAudit, FlowError, FlowMail,
    FlowPolicy, FlowStores, LinkAllowances, MailFlow, MailPolicies, MailPolicy, PasswordSignIn,
    PurgeStep, SecondFactors,
};
use aster_forge_auth::mfa::{MfaSecretKeys, MfaStore, MfaStoreError, SecondFactorBudget};
use aster_forge_auth::sign_in::{PendingSignIn, SignInDecision, SignInPurpose};
use aster_forge_auth::verification::{
    Allowance, AllowanceCount, AllowanceWindow, CodeAttempts, CodeDigits, CodePolicy, CooldownKey,
    CooldownPeriod, Lifetime, TokenKeys, TokenTtl,
};
use aster_forge_cache::{CacheMetrics, MemoryCache};
use aster_forge_crypto::MasterKey;
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db::transaction::TransactionRef;
use aster_forge_db_migration::ForgeMigrations;
use aster_forge_mail::MailOutboxCreate;
use aster_forge_tasks::TaskWakeup;
use aster_forge_utils::time::TimeSource;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::UsernamePolicy;

/// The test product: no email codes, and it refuses everything else.
pub struct NoEmailCodes;

/// The test product's error, which it never returns.
#[derive(Debug)]
pub enum Never {}

impl std::fmt::Display for Never {
    fn fmt(&self, _formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {}
    }
}

impl std::error::Error for Never {}

const UNREACHABLE: &str = "the second-factor tests mail nothing and audit nothing";

impl AccountHooks for NoEmailCodes {
    type Error = Never;
    type Profile = ();
    type Context = ();
    type PurgeEffects = ();

    fn lock_profile_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> impl Future<Output = Result<Option<()>, Never>> + Send {
        std::future::ready(Ok(None))
    }

    fn admits_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _profile: &(),
        _flow: MailFlow,
    ) -> impl Future<Output = Result<bool, Never>> + Send {
        std::future::ready(Ok(false))
    }

    fn has_passkey(&self, _account: &Account) -> impl Future<Output = Result<bool, Never>> + Send {
        std::future::ready(Ok(false))
    }

    fn flow_mail(
        &self,
        _mail: &FlowMail<'_>,
        _profile: Option<&()>,
        _context: &(),
    ) -> Result<MailOutboxCreate, Never> {
        unreachable!("{UNREACHABLE}")
    }

    fn flow_audit(
        &self,
        _audit: &FlowAudit<'_>,
        _context: &(),
    ) -> Result<Option<AuditLogCreate>, Never> {
        unreachable!("{UNREACHABLE}")
    }

    fn remove_unactivated_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> impl Future<Output = Result<ExpiredRegistration, Never>> + Send {
        std::future::ready(Ok(ExpiredRegistration::Keep))
    }

    fn remove_credentials_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> impl Future<Output = Result<(), Never>> + Send {
        std::future::ready(Ok(()))
    }

    fn account_deleted_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> impl Future<Output = Result<(), Never>> + Send {
        std::future::ready(Ok(()))
    }

    fn purge_effects(&self) {}

    fn purge_deleted_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &DeletedAccount,
        (): &mut (),
    ) -> impl Future<Output = Result<PurgeStep, Never>> + Send {
        std::future::ready(Ok(PurgeStep::Done))
    }

    fn admits_new_address_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _address: &NormalizedEmail,
    ) -> impl Future<Output = Result<bool, Never>> + Send {
        std::future::ready(Ok(false))
    }

    #[cfg(feature = "external")]
    fn account_created_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _display_name: Option<&str>,
        _context: &(),
    ) -> impl Future<Output = Result<(), Never>> + Send {
        std::future::ready(Ok(()))
    }

    fn account_recovered_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _credentials: aster_forge_auth::accounts::lifecycle::ResetCredentials,
    ) -> impl Future<Output = Result<(), Never>> + Send {
        std::future::ready(Ok(()))
    }

    /// No account of this product has email codes.
    fn email_code_factor_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> impl Future<Output = Result<bool, Never>> + Send {
        std::future::ready(Ok(false))
    }

    fn may_administer_in(
        &self,
        _txn: TransactionRef<'_>,
        _actor: AdminActor,
        _request: AdminRequest<'_>,
    ) -> impl Future<Output = Result<Permission, Never>> + Send {
        std::future::ready(Ok(Permission::Refused))
    }

    fn is_retryable(&self, _error: &Never) -> bool {
        false
    }
}

/// `migrations` with the tables the account flows' stores need beside the MFA domain: the
/// verification tokens and allowances, the mail outbox and the audit log.
pub fn with_flow_tables(migrations: ForgeMigrations) -> ForgeMigrations {
    let migrations = migrations
        .extend(aster_forge_auth::verification::migrations())
        .extend(aster_forge_mail::migrations())
        .extend(aster_forge_audit::migrations())
        .extend(aster_forge_tasks::migrations());
    // The flows' executors delete the account's external identities with feature `external`.
    #[cfg(feature = "external")]
    let migrations = migrations.extend(aster_forge_auth::external::store::migrations());
    migrations
}

/// The test product's account flows over `ready` (migrated [`with_flow_tables`] on `db`), with
/// `keys` for the MFA store they hold; the audit store's writer handles are `db` too.
pub async fn flows(
    ready: &ForgeReady,
    db: &sea_orm::DatabaseConnection,
    keys: MfaSecretKeys,
    master: &MasterKey,
    clock: Arc<dyn TimeSource>,
) -> AccountFlows<NoEmailCodes> {
    let stores = FlowStores::connect(
        ready,
        TokenKeys::derive(master),
        CooldownKey::derive(master),
        aster_forge_utils::id::RuntimeId::generate(),
        &aster_forge_audit::AuditLogStore::connect(
            ready,
            aster_forge_db::DbHandles::single(db.clone()),
        )
        .expect("audit store"),
        SecondFactors::Mfa(MfaStore::connect(ready, keys).expect("mfa store")),
    )
    .expect("flow stores");
    let backoff = LoginBackoff::new(
        Arc::new(MemoryCache::new(60, CacheMetrics::disabled())),
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        aster_forge_auth::credentials::LoginBackoffPolicy::new(
            aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_THRESHOLD,
            aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_WINDOW,
            aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
            aster_forge_auth::credentials::DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
            aster_forge_auth::credentials::AttemptBucket {
                limit: aster_forge_cache::GcraLimitConfig::new(
                    std::num::NonZeroU64::MIN,
                    std::num::NonZeroU32::new(1000).unwrap(),
                )
                .unwrap(),
                fallback: aster_forge_cache::GcraFallback::Local,
            },
        )
        .unwrap(),
        clock,
    );
    let hasher = PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::new::<1>(),
        PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(8, 1, 1, 32).expect("work factor"),
            PasswordHashVerificationLimits::new(64, 1, 1, 32).expect("limits"),
        )
        .expect("policy"),
    );
    let credentials = CredentialVerifier::new(hasher, backoff, UsernamePolicy::ASCII_4_TO_16)
        .await
        .expect("verifier");
    let (flows, _worker) = AccountFlows::new(
        stores,
        credentials,
        NoEmailCodes,
        policy(),
        TaskWakeup::default(),
        aster_forge_tasks::TaskQueue::new(
            aster_forge_tasks::TaskStore::connect(
                ready,
                aster_forge_utils::id::RuntimeId::generate(),
            )
            .expect("task store"),
            aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test"),
        ),
    );
    flows
}

/// The second-factor step as a product runs it: whether email codes are a second factor of the
/// account (here never), then `MfaStore::second_factor_in`.
pub async fn second_factor_in<
    't,
    S: aster_forge_auth::Precedes<aster_forge_auth::stage::Mfa>,
    P: SignInPurpose,
>(
    flows: &AccountFlows<NoEmailCodes>,
    mfa: &MfaStore,
    pending: PendingSignIn<'t, S, P>,
    input: P::Input<'_>,
    budget: &SecondFactorBudget,
) -> Result<SignInDecision<'t, P>, MfaStoreError> {
    let email_codes = match flows.email_codes_in(&pending, &()).await {
        Ok(email_codes) => email_codes,
        Err(FlowError::Hook(never)) => match never {},
        Err(error) => panic!("email codes: {error}"),
    };
    mfa.second_factor_in(pending, input, budget, &email_codes)
        .await
}

fn policy() -> FlowPolicy {
    let allowance = || {
        Allowance::new(&[AllowanceWindow::new(
            AllowanceCount::try_from(1_u64).expect("count"),
            CooldownPeriod::try_from(60_u64).expect("period"),
        )])
        .expect("allowance")
    };
    let mail = || {
        MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            LinkAllowances::new(allowance(), allowance()),
        )
    };
    FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        PasswordSignIn::Enabled,
        MailPolicies {
            password_reset: mail(),
            activation: LinkAllowances::new(allowance(), allowance()),
            email_change: mail(),
        },
        EmailCodePolicy::new(
            CodePolicy::new(
                CodeDigits::new::<6>(),
                CodeAttempts::new::<3>(),
                Lifetime::new(TokenTtl::secs::<600>()),
            ),
            allowance(),
        ),
        allowance(),
        r#"["https://accounts.example.test"]"#.parse().expect("origins"),
    )
}
