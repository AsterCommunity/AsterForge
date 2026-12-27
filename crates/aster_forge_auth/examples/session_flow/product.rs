//! The example product's part of the account flows: its `AccountHooks`. It keeps no rows of its
//! own (a real product locks and reads its profile row in `lock_profile_in`, as an `async fn`),
//! mails nothing, and writes the audit entries the flows name; its hooks answer at once.

use std::error::Error;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

use aster_forge_audit::{AuditLogCreate, AuditLogStore};
use aster_forge_auth::AccountId;
use aster_forge_auth::accounts::lifecycle::{ExpiredRegistration, Permission};
use aster_forge_auth::accounts::{Account, AdminActor, DeletedAccount};
use aster_forge_auth::credentials::{
    AttemptBucket, CredentialVerifier, DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
    DEFAULT_LOGIN_BACKOFF_MAX_DELAY, DEFAULT_LOGIN_BACKOFF_THRESHOLD, DEFAULT_LOGIN_BACKOFF_WINDOW,
    LoginBackoff, LoginBackoffPolicy, PasswordHashConcurrency, PasswordHashRuntime,
};
#[cfg(feature = "mfa")]
use aster_forge_auth::flows::EmailCodePolicy;
use aster_forge_auth::flows::{
    AccountFlows, AccountHooks, AdminRequest, FlowAudit, FlowMail, FlowPolicy, FlowStores,
    LinkAllowances, MailFlow, MailPolicies, MailPolicy, PasswordSignIn, PurgeStep, SecondFactors,
};
use aster_forge_auth::sign_in::NoSecondFactors;
use aster_forge_auth::verification::{
    Allowance, AllowanceCount, AllowanceWindow, CooldownKey, CooldownPeriod, Lifetime, TokenKeys,
    TokenTtl,
};
#[cfg(feature = "mfa")]
use aster_forge_auth::verification::{CodeAttempts, CodeDigits, CodePolicy};
use aster_forge_cache::{
    CacheBackend, CacheMetrics, GcraFallback, GcraLimitConfig, GcraLimiter, MemoryCache,
    RedisEvictionPolicy,
};
use aster_forge_crypto::MasterKey;
use aster_forge_db::DbHandles;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db::transaction::TransactionRef;
use aster_forge_mail::MailOutboxCreate;
use aster_forge_tasks::{TaskQueue, TaskStore, TaskWakeup};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimeSource;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::UsernamePolicy;

/// The example product.
pub struct Product;

/// What a request carries to the audit (a real product: the client address, its user agent).
#[derive(Clone)]
pub struct Request;

/// The example product's error: it mails nothing.
#[derive(Debug, thiserror::Error)]
#[error("the example product mails nothing")]
pub struct NoMail;

impl AccountHooks for Product {
    type Error = NoMail;
    type Profile = ();
    type Context = Request;
    type PurgeEffects = ();

    fn lock_profile_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> impl Future<Output = Result<Option<()>, NoMail>> + Send {
        std::future::ready(Ok(Some(())))
    }

    fn admits_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _profile: &(),
        _flow: MailFlow,
    ) -> impl Future<Output = Result<bool, NoMail>> + Send {
        std::future::ready(Ok(false))
    }

    fn has_passkey(&self, _account: &Account) -> impl Future<Output = Result<bool, NoMail>> + Send {
        std::future::ready(Ok(false))
    }

    fn flow_mail(
        &self,
        _mail: &FlowMail<'_>,
        _profile: Option<&()>,
        _context: &Request,
    ) -> Result<MailOutboxCreate, NoMail> {
        Err(NoMail)
    }

    fn flow_audit(
        &self,
        audit: &FlowAudit<'_>,
        _context: &Request,
    ) -> Result<Option<AuditLogCreate>, NoMail> {
        Ok(Some(AuditLogCreate {
            idempotency_key: audit.idempotency_key().clone(),
            // The administrator, the account itself, or the system (`0`) for the command line.
            user_id: audit.actor().map_or(0, AccountId::get),
            action: audit.event().as_str().to_owned(),
            entity_type: "user".to_owned(),
            entity_id: audit.account().id().map(AccountId::get),
            entity_name: None,
            details: None,
            ip_address: None,
            user_agent: None,
        }))
    }

    fn remove_unactivated_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> impl Future<Output = Result<ExpiredRegistration, NoMail>> + Send {
        std::future::ready(Ok(ExpiredRegistration::Remove))
    }

    fn remove_credentials_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> impl Future<Output = Result<(), NoMail>> + Send {
        std::future::ready(Ok(()))
    }

    fn account_deleted_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> impl Future<Output = Result<(), NoMail>> + Send {
        std::future::ready(Ok(()))
    }

    fn purge_effects(&self) {}

    fn purge_deleted_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &DeletedAccount,
        (): &mut (),
    ) -> impl Future<Output = Result<PurgeStep, NoMail>> + Send {
        std::future::ready(Ok(PurgeStep::Done))
    }

    fn admits_new_address_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _address: &NormalizedEmail,
    ) -> impl Future<Output = Result<bool, NoMail>> + Send {
        std::future::ready(Ok(true))
    }

    fn account_recovered_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _credentials: aster_forge_auth::accounts::lifecycle::ResetCredentials,
    ) -> impl Future<Output = Result<(), NoMail>> + Send {
        std::future::ready(Ok(()))
    }

    #[cfg(feature = "mfa")]
    fn email_code_factor_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> impl Future<Output = Result<bool, NoMail>> + Send {
        std::future::ready(Ok(false))
    }

    #[cfg(feature = "external")]
    fn account_created_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _display_name: Option<&str>,
        _context: &Request,
    ) -> impl Future<Output = Result<(), NoMail>> + Send {
        std::future::ready(Ok(()))
    }

    /// One rule for every administrator's request; this product lets its route guard decide.
    fn may_administer_in(
        &self,
        _txn: TransactionRef<'_>,
        _actor: AdminActor,
        _request: AdminRequest<'_>,
    ) -> impl Future<Output = Result<Permission, NoMail>> + Send {
        std::future::ready(Ok(Permission::Allowed))
    }

    fn is_retryable(&self, _error: &NoMail) -> bool {
        false
    }
}

/// The product's account flows over `ready` (migrated with the account, verification, mail and
/// audit sets), and their password verifier, which checks and hashes new passwords. A product loads its master key and
/// spawns the flows' worker, which delivers their mail; this example mails nothing.
///
/// # Errors
///
/// A store whose tables `ready` lacks, or a verifier that refuses to start.
pub async fn flows(
    ready: &ForgeReady,
    db: &sea_orm::DatabaseConnection,
    no_second: NoSecondFactors,
    source: Arc<dyn TimeSource>,
) -> Result<(AccountFlows<Product>, CredentialVerifier<UsernamePolicy>), Box<dyn Error>> {
    let master = MasterKey::generate();
    let stores = FlowStores::connect(
        ready,
        TokenKeys::derive(&master),
        CooldownKey::derive(&master),
        RuntimeId::generate(),
        &AuditLogStore::connect(ready, DbHandles::single(db.clone()))?,
        SecondFactors::None(no_second),
    )?;
    let hasher = PasswordHashRuntime::new(PasswordHashConcurrency::new::<1>());
    let cache: Arc<dyn CacheBackend> = Arc::new(MemoryCache::new(60, CacheMetrics::disabled()));
    // The product's one GCRA limiter on the same cache, which also holds each identifier's
    // attempt bucket.
    let limiter = GcraLimiter::new(
        Arc::clone(&cache),
        RedisEvictionPolicy::RequireNoEviction,
        Arc::clone(&source),
    )
    .await?;
    // The product's `[rate_limit]` auth tier, and its choice for a Redis outage: availability.
    let auth_tier = GcraLimitConfig::new(
        NonZeroU64::new(2).ok_or("zero")?,
        NonZeroU32::new(5).ok_or("zero")?,
    )?;
    let backoff_policy = LoginBackoffPolicy::new(
        DEFAULT_LOGIN_BACKOFF_THRESHOLD,
        DEFAULT_LOGIN_BACKOFF_WINDOW,
        DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
        DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
        AttemptBucket {
            limit: auth_tier,
            fallback: GcraFallback::Local,
        },
    )?;
    let credentials = CredentialVerifier::new(
        hasher,
        LoginBackoff::new(
            cache,
            limiter,
            ReverseDns::new("com.example.product.login"),
            backoff_policy,
            source,
        ),
        UsernamePolicy::ASCII_4_TO_16,
    )
    .await?;
    let (flows, _worker) = AccountFlows::new(
        stores,
        credentials.clone(),
        Product,
        policy()?,
        TaskWakeup::default(),
        // The product's task queue: a deletion queues the account purge in it.
        TaskQueue::new(
            TaskStore::connect(ready, RuntimeId::generate())?,
            ReverseDns::new("com.example.product"),
        ),
    );
    Ok((flows, credentials))
}

/// The flows' policy: password sign-in on, one mail of each kind a minute.
fn policy() -> Result<FlowPolicy, Box<dyn Error>> {
    let allowance = || -> Result<Allowance, Box<dyn Error>> {
        Ok(Allowance::new(&[AllowanceWindow::new(
            AllowanceCount::try_from(1_u64)?,
            CooldownPeriod::try_from(60_u64)?,
        )])?)
    };
    let mail = || -> Result<MailPolicy, Box<dyn Error>> {
        Ok(MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            LinkAllowances::new(allowance()?, allowance()?),
        ))
    };
    Ok(FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        PasswordSignIn::Enabled,
        MailPolicies {
            password_reset: mail()?,
            activation: LinkAllowances::new(allowance()?, allowance()?),
            email_change: mail()?,
        },
        #[cfg(feature = "mfa")]
        EmailCodePolicy::new(
            CodePolicy::new(
                CodeDigits::new::<6>(),
                CodeAttempts::new::<3>(),
                Lifetime::new(TokenTtl::secs::<600>()),
            ),
            allowance()?,
        ),
        allowance()?,
        // The product's public site origins (its `public_site_url` setting): a mailed link points
        // at the one the request names, else the first.
        r#"["https://accounts.example.com"]"#.parse()?,
    ))
}
