//! Account rows, policies, credentials and stores shared by the flow tests.

use aster_forge_auth::AccountPublicId;
use aster_forge_auth::credentials::{LoginBackoff, PasswordHashConcurrency, PasswordHashRuntime};
#[cfg(feature = "mfa")]
use aster_forge_auth::flows::EmailCodePolicy;
use aster_forge_auth::verification::{Allowance, AllowanceCount, AllowanceWindow, CooldownPeriod};
#[cfg(feature = "mfa")]
use aster_forge_auth::verification::{CodeAttempts, CodeDigits, CodePolicy};
use aster_forge_crypto::{
    MasterKey, PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::schema::ForgeStore as _;

use super::{
    ACCOUNTS_TABLE, Arc, CacheMetrics, ConnectionTrait, CooldownKey, CredentialVerifier,
    DatabaseBackend, DatabaseConnection, DateTime, FlowPolicy, FlowStores, ForgeMigrations,
    ForgeReady, Lifetime, LinkAllowances, MailPolicies, MailPolicy, ManualClock, MemoryCache,
    NoProduct, PasswordSignIn, PublicSiteOrigins, RegistrationWindow, SecondFactors, Statement, T0,
    TimeSource, TokenKeys, TokenTtl, UsernamePolicy, Utc, Value, at, lock, product_hooks,
    run_product_migrations,
};

/// An account row in `standing` and `status`, named `user<id>` / `user<id>@example.com`.
pub(super) async fn seed(db: &DatabaseConnection, id: i64, standing: &str, status: &str) {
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

pub(super) fn allowance(windows: &[(u64, u64)]) -> Allowance {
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
pub(super) fn policy(password_sign_in: PasswordSignIn) -> FlowPolicy {
    policy_on(password_sign_in, product_hooks::origins())
}

/// [`policy`] with these public origins.
pub(super) fn policy_on(
    password_sign_in: PasswordSignIn,
    origins: PublicSiteOrigins,
) -> FlowPolicy {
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
pub(super) fn email_codes() -> EmailCodePolicy {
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
pub(super) fn hasher() -> PasswordHashRuntime {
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
pub(super) async fn verifier(clock: &Arc<ManualClock>) -> CredentialVerifier<UsernamePolicy> {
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

pub(super) fn master() -> MasterKey {
    MasterKey::new("k".repeat(16) + &"0123456789abcdef".repeat(2)).expect("key")
}

/// The product's startup on `db`, its stores reading `clock` (a rerun finds nothing to migrate).
pub(super) async fn ready_on(db: &DatabaseConnection, clock: &Arc<ManualClock>) -> ForgeReady {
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
pub(super) fn flow_stores(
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
