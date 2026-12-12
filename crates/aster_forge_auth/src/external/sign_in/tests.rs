//! The external sign-in kernel (K7) on `SQLite`, `PostgreSQL` and `MySQL`: what a callback decides,
//! the provider's lock, the silent proof, and two first callbacks at once.

use crate::accounts::lifecycle::{ExpiredRegistration, Permission};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::accounts::{Account, AccountStore, AdminActor, EmailStanding};
use crate::credentials::{
    CredentialVerifier, LoginBackoff, PasswordHashConcurrency, PasswordHashRuntime,
};
#[cfg(feature = "mfa")]
use crate::flows::EmailCodePolicy;
use crate::flows::{
    AccountFlows, AccountHooks, AdminRequest, FlowAudit, FlowMail, FlowPolicy, FlowStores,
    MailFlow, MailPolicies, MailPolicy, PasswordSignIn, SecondFactors,
};
use crate::sign_in::NoSecondFactors;
use crate::stage::Flow;
use crate::verification::{
    Allowance, AllowanceCount, AllowanceWindow, CooldownKey, CooldownPeriod, Lifetime, TokenKeys,
    TokenTtl,
};
#[cfg(feature = "mfa")]
use crate::verification::{CodeAttempts, CodeDigits, CodePolicy};
use crate::{AccountId, AuthConnection};
use aster_forge_audit::AuditLogCreate;
use aster_forge_cache::{CacheMetrics, MemoryCache};
use aster_forge_crypto::{
    MasterKey, PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db::transaction::{TransactionRef, with_transaction};
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use aster_forge_external_auth::flow::EmailVerification;
use aster_forge_mail::MailOutboxCreate;
use aster_forge_tasks::TaskWakeup;
use aster_forge_utils::net::TrustedProxies;
use aster_forge_utils::time::{SystemClock, TimeSource};
use aster_forge_utils::url::RequestOrigin;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::UsernamePolicy;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, Statement};

use super::{
    AccountCreation, ExternalFlows, ExternalHooks, ExternalRejection, ExternalSignIn,
    ExternalStores, LoginCallback, ProviderPolicy, SignedInHow,
};
use crate::cookies::{CookieHeaders, CookieTransport};
use crate::external::store::ProviderId;
use crate::external::store::flows::{BrowserBinding, FlowLifetime, NewLoginFlow, StateHash};
use crate::external::testing::{Backend, NoProduct, lock, seed_accounts};
use aster_forge_external_auth::flow::ExternalAuthProfile;
use aster_forge_external_auth::provider::ExternalAuthProviderKind;

/// The origin of the test requests: the configured one.
static REQUEST: std::sync::LazyLock<RequestOrigin> = std::sync::LazyLock::new(|| {
    TrustedProxies::default().request_origin(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 9)),
        aster_forge_utils::net::OriginFields {
            scheme: aster_forge_utils::net::Scheme::Https,
            host: Some("accounts.example.test"),
            forwarded_proto: None,
            forwarded_host: None,
        },
    )
});

mod callback;
mod clearing;
mod cookie;
mod deletion;
mod judged;
mod link;
mod mail_step;
#[cfg(feature = "database-container-tests")]
mod race;
mod start;

/// The provider the scenarios sign in through.
const PROVIDER: ProviderId = ProviderId::new(1);

/// A hook's pause: it tells the first and waits for the second.
type Pause = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

/// What the test product's hooks say and saw.
#[derive(Default)]
struct State {
    policy: Mutex<Option<ProviderPolicy>>,
    created: Mutex<Vec<(AccountId, Option<String>)>>,
    provider_locks: AtomicUsize,
    /// The mails the flows composed: their kind, recipient, link and pending id.
    mails: Mutex<Vec<Sent>>,
    /// While set, the first `account_created_in` tells `reached` and waits for `release`.
    pause: Mutex<Option<Pause>>,
    /// The provider rows are the `product_providers` table (`PostgreSQL`, `MySQL`): locked shared
    /// by `lock_provider_in` and deleted by `delete_provider_row_in`.
    provider_table: std::sync::atomic::AtomicBool,
    /// While set, the `lock_provider_in` call with this number (`provider_locks` after it counts
    /// itself) tells `reached` once it holds the row and waits for `release`.
    provider_pause: Mutex<Option<(usize, Pause)>>,
}

/// A mail as the test product composed it.
#[derive(Clone, Debug)]
struct Sent {
    kind: &'static str,
    to: String,
    /// The public origin of the mail's link.
    origin: Option<String>,
    link: Option<String>,
    pending: Option<String>,
}

/// The test product: one implementation of both hook traits, its state shared by every clone.
///
/// Every async hook is an `async fn`, as a product writes it (#690): a hook whose signature a
/// product cannot implement that way (one that names a lock-stage generic, or borrows something
/// not known to be `Sync` across the future) fails to compile here. Keep them `async fn`.
#[derive(Clone, Default)]
struct Product(Arc<State>);

#[derive(Debug)]
struct Failed;

impl std::fmt::Display for Failed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("failed")
    }
}

impl std::error::Error for Failed {}

/// The await point of a test hook, with its arguments (the transaction among them) held across it,
/// where a product runs its own statements: the hook's future must be `Send` with them.
async fn held_across_an_await() {
    tokio::task::yield_now().await;
}

impl AccountHooks for Product {
    type Error = Failed;
    type Profile = ();
    type Context = &'static str;

    async fn lock_profile_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> Result<Option<()>, Failed> {
        held_across_an_await().await;
        Ok(Some(()))
    }

    async fn admits_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _profile: &(),
        _flow: MailFlow,
    ) -> Result<bool, Failed> {
        held_across_an_await().await;
        Ok(true)
    }

    fn flow_mail(
        &self,
        mail: &FlowMail<'_>,
        _context: &&'static str,
    ) -> Result<MailOutboxCreate, Failed> {
        let sent = match mail {
            FlowMail::ExternalMailStep(step) => Sent {
                kind: "external_mail_step",
                to: step.to().to_owned(),
                origin: Some(origin_of(&step.url(LINK_PAGE))),
                link: Some(fragment_value(&step.url(LINK_PAGE), "token")),
                pending: Some(fragment_value(&step.url(LINK_PAGE), "pending")),
            },
            FlowMail::SignInMethodAdded(_) => Sent {
                kind: "sign_in_method_added",
                to: mail.recipient().to_owned(),
                origin: None,
                link: None,
                pending: None,
            },
            _ => return Err(Failed),
        };
        let row = MailOutboxCreate {
            idempotency_key: mail.idempotency_key().clone(),
            template_code: aster_forge_mail::MailTemplateCode::new(sent.kind),
            to_address: sent.to.clone(),
            to_name: None,
            payload_json: serde_json::json!({}).to_string().into(),
            supersede: aster_forge_mail::MailSupersede::Never,
        };
        self.0.mails.lock().expect("mails").push(sent);
        Ok(row)
    }

    fn flow_audit(
        &self,
        audit: &FlowAudit<'_>,
        context: &&'static str,
    ) -> Result<Option<AuditLogCreate>, Failed> {
        Ok(Some(AuditLogCreate {
            idempotency_key: audit.idempotency_key().clone(),
            user_id: audit.account().id().map_or(0, AccountId::get),
            action: audit.event().as_str().to_owned(),
            entity_type: "user".to_owned(),
            entity_id: audit.account().id().map(AccountId::get),
            entity_name: None,
            details: None,
            ip_address: None,
            user_agent: Some((*context).to_owned()),
        }))
    }

    async fn remove_unactivated_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> Result<ExpiredRegistration, Failed> {
        held_across_an_await().await;
        Ok(ExpiredRegistration::Keep)
    }

    async fn remove_credentials_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> Result<(), Failed> {
        held_across_an_await().await;
        Ok(())
    }

    async fn account_deleted_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> Result<(), Failed> {
        held_across_an_await().await;
        Ok(())
    }

    async fn admits_new_address_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _address: &NormalizedEmail,
    ) -> Result<bool, Failed> {
        held_across_an_await().await;
        Ok(true)
    }

    async fn account_created_in(
        &self,
        _txn: TransactionRef<'_>,
        account: &Account,
        display_name: Option<&str>,
        _context: &&'static str,
    ) -> Result<(), Failed> {
        let pause = self.0.pause.lock().expect("pause").take();
        if let Some((reached, release)) = pause {
            reached.notify_one();
            release.notified().await;
        }
        self.0
            .created
            .lock()
            .expect("created")
            .push((account.id(), display_name.map(str::to_owned)));
        Ok(())
    }

    async fn account_recovered_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _credentials: crate::flows::ResetCredentials,
    ) -> Result<(), Failed> {
        held_across_an_await().await;
        Ok(())
    }

    #[cfg(feature = "mfa")]
    async fn email_code_factor_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> Result<bool, Failed> {
        held_across_an_await().await;
        Ok(false)
    }

    async fn may_administer_in(
        &self,
        _txn: TransactionRef<'_>,
        _actor: AdminActor,
        request: AdminRequest<'_>,
    ) -> Result<Permission, Failed> {
        held_across_an_await().await;
        // Deletions only: the deletion test (O27) deletes an account the provider created.
        Ok(match request {
            AdminRequest::Delete { .. } => Permission::Allowed,
            _ => Permission::Refused,
        })
    }

    fn is_retryable(&self, _error: &Failed) -> bool {
        false
    }
}

impl ExternalHooks for Product {
    /// The provider as the test set it now, for any provider id (nothing to lock: the product's
    /// row is the state).
    async fn lock_provider_in(
        &self,
        txn: TransactionRef<'_>,
        provider: ProviderId,
    ) -> Result<Option<ProviderPolicy>, Failed> {
        held_across_an_await().await;
        let call = self.0.provider_locks.fetch_add(1, Ordering::SeqCst) + 1;
        if self.0.provider_table.load(Ordering::SeqCst) {
            let sql = format!(
                "SELECT id FROM product_providers WHERE id = {} FOR SHARE",
                provider.get()
            );
            let row = txn
                .query_one_raw(Statement::from_string(txn.get_database_backend(), sql))
                .await
                .map_err(|_error| Failed)?;
            if row.is_none() {
                return Ok(None);
            }
            let pause = {
                let mut slot = self.0.provider_pause.lock().expect("pause");
                if slot.as_ref().is_some_and(|(at, _)| *at == call) {
                    slot.take()
                } else {
                    None
                }
            };
            if let Some((_, (reached, release))) = pause {
                reached.notify_one();
                release.notified().await;
            }
        }
        Ok(self.0.policy.lock().expect("policy").clone())
    }

    async fn delete_provider_row_in(
        &self,
        txn: TransactionRef<'_>,
        provider: ProviderId,
    ) -> Result<bool, Failed> {
        held_across_an_await().await;
        if !self.0.provider_table.load(Ordering::SeqCst) {
            return Ok(true);
        }
        let sql = format!(
            "DELETE FROM product_providers WHERE id = {}",
            provider.get()
        );
        let deleted = txn.execute_sql(&sql).await.map_err(|_error| Failed)?;
        Ok(deleted.rows_affected() == 1)
    }
}

/// A provider that creates accounts at once, for any domain, authoritative for `corp.example`.
fn open_policy() -> ProviderPolicy {
    ProviderPolicy {
        enabled: true,
        display_name: "Example IdP".to_owned(),
        kind: ExternalAuthProviderKind::Oidc,
        account_creation: AccountCreation::Immediate,
        registration_open: true,
        allowed_domains: None,
        authoritative_domains: vec!["corp.example".to_owned()],
        trusted_tenant: None,
    }
}

struct World {
    db: DatabaseConnection,
    product: Product,
    flows: ExternalFlows<Product>,
    accounts: AccountStore,
}

/// The tables of the accounts, their flows (verification, mail, audit) and external auth, their
/// stores reading `clock`.
async fn migrate_at(db: &DatabaseConnection, clock: Arc<dyn TimeSource>) -> ForgeReady {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new()
            .extend(crate::accounts::migrations())
            .extend(crate::verification::migrations())
            .extend(aster_forge_mail::migrations())
            .extend(aster_forge_audit::migrations())
            .extend(crate::external::store::migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(clock),
    )
    .await
    .expect("migrate")
}

fn allowance() -> Allowance {
    Allowance::new(&[AllowanceWindow::new(
        AllowanceCount::try_from(1_u64).expect("count"),
        CooldownPeriod::try_from(60_u64).expect("period"),
    )])
    .expect("allowance")
}

/// The account flows' policy, links on `origins`.
fn flow_policy(usernames: UsernamePolicy, origins: &str) -> FlowPolicy {
    let mail = || {
        MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            allowance(),
            allowance(),
        )
    };
    FlowPolicy::new(
        usernames,
        PasswordSignIn::Enabled,
        MailPolicies {
            password_reset: mail(),
            activation: mail(),
            email_change: mail(),
        },
        #[cfg(feature = "mfa")]
        EmailCodePolicy::new(
            CodePolicy::new(
                CodeDigits::new::<6>(),
                CodeAttempts::new::<3>(),
                Lifetime::new(TokenTtl::secs::<600>()),
            ),
            allowance(),
        ),
        allowance(),
        origins.parse().expect("origins"),
    )
}

async fn world_on(db: DatabaseConnection) -> World {
    world_with(db, UsernamePolicy::ASCII_4_TO_16, Arc::new(SystemClock)).await
}

/// The world on `db` (migrated, accounts 1–9 seeded), its accounts created with `usernames`, the
/// external flows' token store reading `token_clock`.
async fn world_with(
    db: DatabaseConnection,
    usernames: UsernamePolicy,
    token_clock: Arc<dyn TimeSource>,
) -> World {
    world_clocked(db, usernames, Arc::new(SystemClock), token_clock).await
}

/// As [`world_with`], every other store (the accounts, the login and pending flows) reading
/// `clock`.
async fn world_clocked(
    db: DatabaseConnection,
    usernames: UsernamePolicy,
    clock: Arc<dyn TimeSource>,
    token_clock: Arc<dyn TimeSource>,
) -> World {
    let ready = migrate_at(&db, clock).await;
    seed_accounts(&db, 1..=9).await.expect("accounts");
    if db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
        // The seeded ids were written explicitly: move the sequence past them, as the import
        // does, so a created account gets a free id.
        db.execute_sql(
            "SELECT setval(pg_get_serial_sequence('aster_forge_auth_accounts', 'id'), \
             (SELECT MAX(id) FROM aster_forge_auth_accounts))",
        )
        .await
        .expect("sequence");
    }
    let accounts = AccountStore::connect(&ready, ()).expect("account store");
    let product = Product::default();
    *product.0.policy.lock().expect("policy") = Some(open_policy());
    let flows = flows_on(&db, &ready, &product, usernames, token_clock).await;
    World {
        db,
        product,
        flows,
        accounts,
    }
}

/// The external flows over `db` (migrated: `ready`), with `product`'s hooks: a second set on
/// another connection shares the product's state.
async fn flows_on(
    db: &DatabaseConnection,
    ready: &ForgeReady,
    product: &Product,
    usernames: UsernamePolicy,
    token_clock: Arc<dyn TimeSource>,
) -> ExternalFlows<Product> {
    // The account flows' stores read `token_clock` (the links' expiry, a pending flow's cap).
    let token_ready = migrate_at(db, token_clock).await;
    let master = MasterKey::generate();
    let stores = FlowStores::connect(
        &token_ready,
        TokenKeys::derive(&master),
        CooldownKey::derive(&master),
        aster_forge_utils::id::RuntimeId::generate(),
        &aster_forge_audit::AuditLogStore::connect(
            ready,
            aster_forge_db::DbHandles::single(db.clone()),
        )
        .expect("audit store"),
        SecondFactors::None(NoSecondFactors::connect(ready).await.expect("no mfa")),
    )
    .expect("flow stores");
    let hasher = PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::new::<1>(),
        PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(8, 1, 1, 32).expect("work factor"),
            PasswordHashVerificationLimits::new(64, 1, 1, 32).expect("limits"),
        )
        .expect("policy"),
    );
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
        crate::credentials::LoginBackoffPolicy::new(
            crate::credentials::DEFAULT_LOGIN_BACKOFF_THRESHOLD,
            crate::credentials::DEFAULT_LOGIN_BACKOFF_WINDOW,
            crate::credentials::DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
            crate::credentials::DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
            crate::credentials::AttemptBucket {
                limit: aster_forge_cache::GcraLimitConfig::new(
                    std::num::NonZeroU64::MIN,
                    std::num::NonZeroU32::new(1000).unwrap(),
                )
                .unwrap(),
                fallback: aster_forge_cache::GcraFallback::Local,
            },
        )
        .unwrap(),
        Arc::new(SystemClock),
    );
    let verifier = CredentialVerifier::new(hasher, backoff, UsernamePolicy::ASCII_4_TO_16)
        .await
        .expect("verifier");
    let (account_flows, _worker) = AccountFlows::new(
        stores,
        verifier,
        product.clone(),
        flow_policy(usernames, r#"["https://accounts.example.test"]"#),
        TaskWakeup::default(),
    );
    ExternalFlows::new(
        ExternalStores::connect(ready).expect("external stores"),
        account_flows,
    )
}

/// A callback of `provider` taken in the browser that started it (the login flow written as
/// `start_login` writes it, without a driver).
async fn callback(world: &World, provider: ProviderId) -> LoginCallback {
    let state = start(world, provider).await;
    take_callback(world, &state)
        .await
        .expect("the browser that started it")
}

/// A login flow of `provider` started in the browser whose cookie is `"browser"`, as
/// `start_login` writes it (without a driver): its `state`.
async fn start(world: &World, provider: ProviderId) -> String {
    let state = super::start::random_token();
    let flows = world.flows.stores.flows.clone();
    let state_hash = StateHash::of(&state);
    with_transaction(&AuthConnection::new(&world.db), async |auth| {
        flows
            .insert_login_in(
                &auth.advance::<Flow>(),
                NewLoginFlow {
                    state: &state_hash,
                    binding: &BrowserBinding::of("browser"),
                    provider,
                    nonce: None,
                    pkce_verifier: None,
                    redirect_uri: "https://app.example/callback",
                    return_path: "/home",
                },
                FlowLifetime::from_secs(super::start::LOGIN_FLOW_SECS).expect("lifetime"),
            )
            .await
    })
    .await
    .expect("login flow");
    state
}

/// The callback of `state`, taken with the browser's cookies beside a stray one.
async fn take_callback(world: &World, state: &str) -> Option<LoginCallback> {
    let answered = world
        .flows
        .begin_callback(
            state,
            CookieHeaders::new(
                &[cookie_header(&["other", "browser"]).as_str()],
                CookieTransport::Https,
            ),
        )
        .await
        .expect("callback");
    if answered.answer.is_some() {
        assert!(
            answered.cookies.is_empty(),
            "taking a callback clears nothing"
        );
    }
    answered.answer
}

/// A request's `Cookie` header carrying an external sign-in cookie of each of `values`, in order,
/// as browsers send them over HTTPS.
fn cookie_header(values: &[&str]) -> String {
    values
        .iter()
        .enumerate()
        .map(|(index, value)| format!("__Host-aster-forge-external-sign-in-{index}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn profile(
    subject: &str,
    email: Option<&str>,
    verification: EmailVerification,
) -> ExternalAuthProfile {
    let mut profile =
        ExternalAuthProfile::new("https://idp.example".to_owned(), subject.to_owned());
    profile.email = email.map(str::to_owned);
    profile.email_verification = verification;
    profile.display_name = Some("Alice Example".to_owned());
    profile.preferred_username = Some("alice".to_owned());
    profile
}

/// The callback's answer. Every answer's cookies are checked: signed in or refused, the sign-in
/// ended and its cookie clears; a pending flow still checks it, so it stays.
async fn finish(world: &World, profile: &ExternalAuthProfile) -> ExternalSignIn {
    let callback = callback(world, PROVIDER).await;
    let answered = world
        .flows
        .finish_callback(callback, profile, &"callback")
        .await
        .expect("finish");
    match answered.answer {
        ExternalSignIn::SignedIn { .. } | ExternalSignIn::Rejected(_) => {
            mail_step::assert_clears_the_browser(&answered.cookies);
        }
        ExternalSignIn::SignInToLink { .. } | ExternalSignIn::VerificationRequired { .. } => {
            assert!(answered.cookies.is_empty(), "{:?}", answered.answer);
        }
    }
    answered.answer
}

fn set_policy(world: &World, change: impl FnOnce(&mut ProviderPolicy)) {
    let mut policy = world.product.0.policy.lock().expect("policy");
    let mut current = policy.clone().unwrap_or_else(open_policy);
    change(&mut current);
    *policy = Some(current);
}

async fn account_by(world: &World, email: &str) -> Account {
    world
        .accounts
        .find_by_email_in(&world.db, &NormalizedEmail::parse(email).expect("email"))
        .await
        .expect("find")
        .expect("an account")
}

async fn has_password(world: &World, id: AccountId) -> bool {
    world
        .db
        .query_one_raw(Statement::from_string(
            world.db.get_database_backend(),
            format!(
                "SELECT password_hash FROM aster_forge_auth_accounts WHERE id = {}",
                id.get()
            ),
        ))
        .await
        .expect("query")
        .expect("a row")
        .try_get_by_index::<Option<String>>(0)
        .expect("hash")
        .is_some()
}

/// One value `sql` reads.
async fn scalar<T: sea_orm::TryGetable>(world: &World, sql: String) -> T {
    world
        .db
        .query_one_raw(Statement::from_string(world.db.get_database_backend(), sql))
        .await
        .expect("query")
        .expect("a row")
        .try_get_by_index::<T>(0)
        .expect("a value")
}

/// How many identities with `subject` are linked.
async fn links_of(world: &World, subject: &str) -> i64 {
    scalar(
        world,
        format!(
            "SELECT COUNT(*) FROM aster_forge_external_auth_identities WHERE subject = '{subject}'"
        ),
    )
    .await
}

/// The provider address the pending flow of `subject` kept (m2: only one the provider vouches
/// for).
async fn pending_email_of(world: &World, subject: &str) -> Option<String> {
    scalar(
        world,
        format!(
            "SELECT provider_email FROM aster_forge_external_auth_pending_flows \
             WHERE subject = '{subject}'"
        ),
    )
    .await
}

/// A verified address creates an assumed account without a password, an authoritative one a
/// proven account; the product's profile hook runs; a second sign-in goes through the link.
async fn a_vouched_address_creates_the_account(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let signed = finish(
        &world,
        &profile(
            "s1",
            Some("Alice@Mail.example"),
            EmailVerification::Verified,
        ),
    )
    .await;
    assert!(matches!(
        signed,
        ExternalSignIn::SignedIn { how: SignedInHow::Created, ref return_path, .. } if return_path == "/home"
    ));
    let account = account_by(&world, "alice@mail.example").await;
    assert_eq!(
        account.standing(),
        EmailStanding::Assumed,
        "merely verified"
    );
    assert!(!has_password(&world, account.id()).await, "no password");
    assert_eq!(
        *world.product.0.created.lock().expect("created"),
        [(account.id(), Some("Alice Example".to_owned()))]
    );
    assert!(matches!(
        finish(
            &world,
            &profile(
                "s1",
                Some("alice@mail.example"),
                EmailVerification::Verified
            )
        )
        .await,
        ExternalSignIn::SignedIn {
            how: SignedInHow::Linked,
            ..
        }
    ));
    let _created = finish(
        &world,
        &profile("s2", Some("bob@corp.example"), EmailVerification::Verified),
    )
    .await;
    assert!(matches!(
        account_by(&world, "bob@corp.example").await.standing(),
        EmailStanding::Proven { .. }
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// No address, an unverified one, a Microsoft or QQ "verified" one, or creation after mail: the
/// mail step, which keeps only an address the provider vouches for. An address an account has:
/// sign in to link. Outside the domain list or
/// registration closed: refused. Nothing is created or linked in any of these.
async fn a_new_identity_is_judged(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let verify =
        |signed: &ExternalSignIn| matches!(signed, ExternalSignIn::VerificationRequired { .. });
    assert!(verify(
        &finish(&world, &profile("n1", None, EmailVerification::Unverified)).await
    ));
    assert!(verify(
        &finish(
            &world,
            &profile("n2", Some("n2@mail.example"), EmailVerification::Unverified)
        )
        .await
    ));
    set_policy(&world, |policy| {
        policy.kind = ExternalAuthProviderKind::Microsoft;
    });
    assert!(verify(
        &finish(
            &world,
            &profile("n3", Some("n3@mail.example"), EmailVerification::Verified)
        )
        .await
    ));
    assert_eq!(
        pending_email_of(&world, "n3").await,
        None,
        "m2: the raw verified flag is never kept"
    );
    assert!(verify(
        &finish(
            &world,
            &profile("n3a", Some("n3a@corp.example"), EmailVerification::Verified)
        )
        .await
    ));
    assert_eq!(
        pending_email_of(&world, "n3a").await,
        None,
        "m2: not in an authoritative domain either, without a trusted tenant's member"
    );
    set_policy(&world, |policy| policy.kind = ExternalAuthProviderKind::Qq);
    assert!(verify(
        &finish(
            &world,
            &profile("n3q", Some("n3q@mail.example"), EmailVerification::Verified)
        )
        .await
    ));
    assert_eq!(
        pending_email_of(&world, "n3q").await,
        None,
        "QQ never verifies"
    );
    set_policy(&world, |policy| {
        policy.kind = ExternalAuthProviderKind::Oidc;
        policy.account_creation = AccountCreation::AfterMailConfirmation;
    });
    assert!(verify(
        &finish(
            &world,
            &profile("n4", Some("n4@mail.example"), EmailVerification::Verified)
        )
        .await
    ));
    assert_eq!(
        pending_email_of(&world, "n4").await.as_deref(),
        Some("n4@mail.example"),
        "a vouched address is kept"
    );
    set_policy(&world, |policy| {
        policy.account_creation = AccountCreation::Immediate;
    });
    assert!(matches!(
        finish(
            &world,
            &profile("n5", Some("user5@example.com"), EmailVerification::Verified)
        )
        .await,
        ExternalSignIn::SignInToLink { .. }
    ));
    assert_eq!(links_of(&world, "n5").await, 0, "O46: nothing is linked");
    set_policy(&world, |policy| {
        policy.allowed_domains = Some(vec!["corp.example".to_owned()]);
    });
    assert!(matches!(
        finish(
            &world,
            &profile("n8", Some("n8@mail.example"), EmailVerification::Verified)
        )
        .await,
        ExternalSignIn::Rejected(ExternalRejection::DomainNotAllowed)
    ));
    set_policy(&world, |policy| {
        policy.allowed_domains = None;
        policy.registration_open = false;
    });
    assert!(matches!(
        finish(
            &world,
            &profile("n7", Some("n7@mail.example"), EmailVerification::Verified)
        )
        .await,
        ExternalSignIn::Rejected(ExternalRejection::RegistrationClosed)
    ));
    assert!(world.product.0.created.lock().expect("created").is_empty());
    for subject in ["n1", "n2", "n3", "n4", "n5", "n7", "n8"] {
        assert_eq!(
            links_of(&world, subject).await,
            0,
            "{subject}: nothing linked"
        );
    }
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A linked identity: refused when the provider is off (read under its lock), when the address is
/// outside its domain list, or through another provider; signed in
/// without an address (m9); its address proven by this sign-in's authoritative claims.
async fn a_linked_identity_is_judged(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let _created = finish(
        &world,
        &profile(
            "l1",
            Some("carol@mail.example"),
            EmailVerification::Verified,
        ),
    )
    .await;
    let carol = account_by(&world, "carol@mail.example").await;
    assert_eq!(carol.standing(), EmailStanding::Assumed);
    assert!(
        matches!(
            finish(&world, &profile("l1", None, EmailVerification::Unverified)).await,
            ExternalSignIn::SignedIn {
                how: SignedInHow::Linked,
                ..
            }
        ),
        "m9: no address signs a linked identity in"
    );
    set_policy(&world, |policy| {
        policy.allowed_domains = Some(vec!["corp.example".to_owned()]);
    });
    assert!(matches!(
        finish(
            &world,
            &profile(
                "l1",
                Some("carol@mail.example"),
                EmailVerification::Verified
            )
        )
        .await,
        ExternalSignIn::Rejected(ExternalRejection::DomainNotAllowed)
    ));
    set_policy(&world, |policy| policy.allowed_domains = None);
    let _signed = finish(
        &world,
        &profile(
            "l1",
            Some("carol@mail.example"),
            EmailVerification::Verified,
        ),
    )
    .await;
    assert_eq!(
        account_by(&world, "carol@mail.example").await.standing(),
        EmailStanding::Assumed,
        "O50: verified outside the authoritative domains proves nothing"
    );
    set_policy(&world, |policy| {
        policy.authoritative_domains = vec!["mail.example".to_owned()];
    });
    let _signed = finish(
        &world,
        &profile(
            "l1",
            Some("carla@mail.example"),
            EmailVerification::Verified,
        ),
    )
    .await;
    assert_eq!(
        account_by(&world, "carol@mail.example").await.standing(),
        EmailStanding::Assumed,
        "O50: an authoritative claim of another address proves nothing"
    );
    let _signed = finish(
        &world,
        &profile(
            "l1",
            Some("carol@mail.example"),
            EmailVerification::Verified,
        ),
    )
    .await;
    assert!(
        matches!(
            account_by(&world, "carol@mail.example").await.standing(),
            EmailStanding::Proven { .. }
        ),
        "the silent proof"
    );
    let other = callback(&world, ProviderId::new(2)).await;
    assert!(matches!(
        world
            .flows
            .finish_callback(
                other,
                &profile(
                    "l1",
                    Some("carol@mail.example"),
                    EmailVerification::Verified
                ),
                &"callback"
            )
            .await
            .expect("finish")
            .answer,
        ExternalSignIn::Rejected(ExternalRejection::LinkedThroughAnotherProvider)
    ));
    set_policy(&world, |policy| policy.enabled = false);
    assert!(matches!(
        finish(
            &world,
            &profile(
                "l1",
                Some("carol@mail.example"),
                EmailVerification::Verified
            )
        )
        .await,
        ExternalSignIn::Rejected(ExternalRejection::ProviderUnavailable)
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

async fn contract(backend: Backend) {
    Box::pin(start::debug_shows_no_state(backend)).await;
    Box::pin(a_vouched_address_creates_the_account(backend)).await;
    Box::pin(a_new_identity_is_judged(backend)).await;
    Box::pin(a_linked_identity_is_judged(backend)).await;
    Box::pin(judged::a_linked_identity_of_an_unavailable_account_is_refused(backend)).await;
    Box::pin(callback::a_callback_is_taken_once_in_its_browser(backend)).await;
    Box::pin(judged::the_creation_judges_again(backend)).await;
    Box::pin(judged::a_taken_address_is_judged_again(backend)).await;
    Box::pin(judged::exhausted_usernames_answer_try_again(backend)).await;
    Box::pin(mail_step::contract(backend)).await;
    Box::pin(link::contract(backend)).await;
    Box::pin(deletion::contract(backend)).await;
    Box::pin(cookie::the_cookie_outlives_every_step_that_checks_it(
        backend,
    ))
    .await;
    Box::pin(cookie::the_link_page_at_the_last_microsecond(backend)).await;
    Box::pin(cookie::the_newest_cookie_is_checked(backend)).await;
    Box::pin(cookie::a_callback_decided_after_the_deadline_starts_again(
        backend,
    ))
    .await;
    Box::pin(start::the_started_cookie_is_forges_and_each_start_names_its_own(backend)).await;
    Box::pin(cookie::a_creation_past_the_deadline_starts_again(backend)).await;
    Box::pin(clearing::a_replayed_callback_clears_only_a_spent_cookie(
        backend,
    ))
    .await;
    Box::pin(clearing::an_expired_login_flow_clears_its_cookie(backend)).await;
    Box::pin(clearing::steps_that_wrote_nothing_clear_only_a_spent_flow(
        backend,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_sign_in() {
    contract(Backend::Sqlite).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_sign_in() {
    contract(Backend::Postgres).await;
    Box::pin(race::two_first_callbacks_create_one_account(
        Backend::Postgres,
    ))
    .await;
    Box::pin(race::an_identity_linked_meanwhile_signs_in_through_the_link(Backend::Postgres)).await;
    Box::pin(race::a_provider_deleted_during_a_sign_in_keeps_no_identity(
        Backend::Postgres,
    ))
    .await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_sign_in() {
    contract(Backend::MySql).await;
    Box::pin(race::two_first_callbacks_create_one_account(Backend::MySql)).await;
    Box::pin(race::an_identity_linked_meanwhile_signs_in_through_the_link(Backend::MySql)).await;
    Box::pin(race::a_provider_deleted_during_a_sign_in_keeps_no_identity(
        Backend::MySql,
    ))
    .await;
}

/// The test product's mail-step page.
const LINK_PAGE: crate::flows::LinkPage = crate::flows::LinkPage::new("/auth/external/confirm");

/// A link URL's origin and fragment, after checking its page.
fn split_link(url: &str) -> (&str, &str) {
    url.split_once("/auth/external/confirm#")
        .expect("the origin, the page, then the fragment")
}

/// The origin of a link URL.
fn origin_of(url: &str) -> String {
    split_link(url).0.to_owned()
}

/// The value of `key` in a link URL's fragment.
fn fragment_value(url: &str, key: &str) -> String {
    split_link(url)
        .1
        .split('&')
        .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
        .expect("the key")
        .to_owned()
}
