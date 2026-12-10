//! The external sign-in kernel (K7) on `SQLite`, `PostgreSQL` and `MySQL`: what a callback decides,
//! the provider's lock, the silent proof, and two first callbacks at once.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use aster_forge_audit::AuditLogCreate;
use aster_forge_auth::accounts::{
    Account, AccountStore, DeletedAccount, EmailStanding, RegistrationWindow,
};
use aster_forge_auth::credentials::{
    CredentialVerifier, LoginBackoff, LoginBackoffPolicy, PasswordHashConcurrency,
    PasswordHashRuntime,
};
use aster_forge_auth::flows::{
    AccountFlows, AccountHooks, AdminChange, Admission, EmailCodePolicy, FlowAudit, FlowMail,
    FlowPolicy, FlowStores, MailPolicy, PasswordSignIn, SecondFactors,
};
use aster_forge_auth::sign_in::NoSecondFactors;
use aster_forge_auth::stage::{Account as AccountStage, Flow, Holder, Identity};
use aster_forge_auth::verification::{
    Allowance, AllowanceCount, AllowanceWindow, CodeAttempts, CodeDigits, CodePolicy, CooldownKey,
    CooldownPeriod, CooldownStore, Lifetime, TokenKeys, TokenTtl, VerificationTokenStore,
};
use aster_forge_auth::{AccountId, AuthConnection, AuthTxn};
use aster_forge_cache::{CacheMetrics, MemoryCache};
use aster_forge_crypto::{
    MasterKey, PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_db::transaction::with_transaction;
use aster_forge_db_migration::{ForgeMigrations, run_product_migrations};
use aster_forge_mail::MailOutboxCreate;
use aster_forge_tasks::TaskWakeup;
use aster_forge_utils::time::{SystemClock, TimeSource};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::UsernamePolicy;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, Statement};

use super::{
    AccountCreation, BrowserProofs, ExternalFlows, ExternalHooks, ExternalRejection,
    ExternalSignIn, ExternalStores, LoginCallback, ProviderLock, ProviderPolicy, SignedInHow,
};
use crate::flow::ExternalAuthProfile;
use crate::provider::ExternalAuthProviderKind;
use crate::store::ProviderId;
use crate::store::flows::{BrowserBinding, FlowLifetime, NewLoginFlow, StateHash};
use crate::testing::{Backend, NoProduct, lock, seed_accounts};

mod link;
mod mail_step;
mod prepared;
#[cfg(feature = "database-container-tests")]
mod race;

/// The provider the scenarios sign in through.
const PROVIDER: ProviderId = ProviderId::new(1);

/// What the test product's hooks say and saw.
#[derive(Default)]
struct State {
    policy: Mutex<Option<ProviderPolicy>>,
    created: Mutex<Vec<(AccountId, Option<String>)>>,
    provider_locks: AtomicUsize,
    /// The mails the flows composed: their kind, recipient, link and pending id.
    mails: Mutex<Vec<Sent>>,
    /// While set, the product refuses every claim (`admits_in` with a claim).
    refuse_claims: std::sync::atomic::AtomicBool,
    /// The identity store `remove_credentials_in` deletes through, as a product's would.
    identities: std::sync::OnceLock<crate::store::ExternalIdentityStore>,
    /// While set, the first `account_created_in` tells `reached` and waits for `release`.
    pause: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

/// A mail as the test product composed it.
#[derive(Clone, Debug)]
struct Sent {
    kind: &'static str,
    to: String,
    link: Option<String>,
    pending: Option<String>,
}

/// The test product: one implementation of both hook traits, its state shared by every clone.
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

impl AccountHooks for Product {
    type Error = Failed;
    type Profile = ();
    type Context = &'static str;

    fn lock_profile_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _account: &Account,
    ) -> impl Future<Output = Result<Option<()>, Failed>> + Send {
        std::future::ready(Ok(Some(())))
    }

    fn admits_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _account: &Account,
        _profile: &(),
        what: Admission,
    ) -> impl Future<Output = Result<bool, Failed>> + Send {
        let refused =
            matches!(what, Admission::Claim(_)) && self.0.refuse_claims.load(Ordering::SeqCst);
        std::future::ready(Ok(!refused))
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
                link: Some(step.link().expose().to_owned()),
                pending: Some(step.pending().to_owned()),
            },
            FlowMail::AccountClaimed(_) => Sent {
                kind: "account_claimed",
                to: mail.recipient().to_owned(),
                link: None,
                pending: None,
            },
            FlowMail::SignInMethodAdded(_) => Sent {
                kind: "sign_in_method_added",
                to: mail.recipient().to_owned(),
                link: None,
                pending: None,
            },
            _ => Sent {
                kind: "other",
                to: mail.recipient().to_owned(),
                link: None,
                pending: None,
            },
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
            user_id: audit.account().id().get(),
            action: audit.event().as_str().to_owned(),
            entity_type: "user".to_owned(),
            entity_id: Some(audit.account().id().get()),
            entity_name: None,
            details: None,
            ip_address: None,
            user_agent: Some((*context).to_owned()),
        }))
    }

    fn remove_unactivated_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _account: &Account,
    ) -> impl Future<Output = Result<bool, Failed>> + Send {
        std::future::ready(Ok(false))
    }

    async fn remove_credentials_in(
        &self,
        txn: &AuthTxn<'_, Identity>,
        account: &Account,
    ) -> Result<(), Failed> {
        if let Some(identities) = self.0.identities.get() {
            identities
                .delete_account_in(txn, account)
                .await
                .map_err(|_| Failed)?;
        }
        Ok(())
    }

    fn account_deleted_in(
        &self,
        _txn: &AuthTxn<'_, Identity>,
        _account: &Account,
    ) -> impl Future<Output = Result<(), Failed>> + Send {
        std::future::ready(Ok(()))
    }

    fn admits_new_address_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _account: &Account,
        _address: &NormalizedEmail,
    ) -> impl Future<Output = Result<bool, Failed>> + Send {
        std::future::ready(Ok(true))
    }

    async fn account_created_in(
        &self,
        txn: &AuthTxn<'_, AccountStage>,
        account: &Account,
        display_name: Option<&str>,
        _context: &&'static str,
    ) -> Result<(), Failed> {
        let pause = self.0.pause.lock().expect("pause").take();
        if let Some((reached, release)) = pause {
            // A plain read, as a product's profile defaults would do: on `MySQL` it fixes the
            // transaction's snapshot before the pause.
            let db = txn.transaction();
            let _snapshot = db
                .query_one_raw(Statement::from_string(
                    db.get_database_backend(),
                    "SELECT COUNT(*) FROM aster_forge_external_auth_prepared_sign_ins".to_owned(),
                ))
                .await
                .map_err(|_| Failed)?;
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

    fn account_recovered_in(
        &self,
        _txn: &AuthTxn<'_, Identity>,
        _account: &Account,
        _credentials_removed: bool,
    ) -> impl Future<Output = Result<(), Failed>> + Send {
        std::future::ready(Ok(()))
    }

    fn email_code_factor_in(
        &self,
        _txn: &AuthTxn<'_, Flow>,
        _account: &Account,
    ) -> impl Future<Output = Result<bool, Failed>> + Send {
        std::future::ready(Ok(false))
    }

    fn may_delete_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _actor: Option<AccountId>,
        _target: &Account,
    ) -> impl Future<Output = Result<bool, Failed>> + Send {
        std::future::ready(Ok(true))
    }

    fn may_release_name_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _actor: Option<AccountId>,
        _target: &DeletedAccount,
    ) -> impl Future<Output = Result<bool, Failed>> + Send {
        std::future::ready(Ok(false))
    }

    fn may_administer_in(
        &self,
        _txn: &AuthTxn<'_, AccountStage>,
        _actor: Option<AccountId>,
        _target: &Account,
        _change: &AdminChange<'_>,
    ) -> impl Future<Output = Result<bool, Failed>> + Send {
        std::future::ready(Ok(true))
    }

    fn is_retryable(&self, _error: &Failed) -> bool {
        false
    }
}

impl ExternalHooks for Product {
    /// The provider as the test set it now, for any provider id (nothing to lock: the product's
    /// row is the state).
    fn lock_provider_in<H: Holder>(
        &self,
        _txn: &AuthTxn<'_, aster_forge_auth::stage::Provider, H>,
        _provider: ProviderId,
        _mode: ProviderLock,
    ) -> impl Future<Output = Result<Option<ProviderPolicy>, Failed>> + Send {
        self.0.provider_locks.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(self.0.policy.lock().expect("policy").clone()))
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
        claims: Some(crate::flow::ClaimSource {
            kind: crate::flow::IdKind::OidcSub,
            issuer: "https://idp.example".to_owned(),
        }),
    }
}

struct World {
    db: DatabaseConnection,
    product: Product,
    flows: ExternalFlows<Product>,
    accounts: AccountStore,
    /// The verifier the flows hash with, for an administrator's temporary password.
    passwords: aster_forge_auth::credentials::CredentialVerifier<UsernamePolicy>,
}

/// The tables of the accounts, their flows (verification, mail, audit) and external auth.
async fn migrate_all(db: &DatabaseConnection) -> ForgeReady {
    migrate_at(db, Arc::new(SystemClock)).await
}

/// As [`migrate_all`], its stores reading `clock`.
async fn migrate_at(db: &DatabaseConnection, clock: Arc<dyn TimeSource>) -> ForgeReady {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new()
            .extend(aster_forge_auth::accounts::migrations())
            .extend(aster_forge_auth::verification::migrations())
            .extend(aster_forge_mail::migrations())
            .extend(aster_forge_audit::migrations())
            .extend(crate::store::migrations()),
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

fn flow_policy() -> FlowPolicy {
    let mail = || {
        MailPolicy::new(
            Lifetime::new(TokenTtl::secs::<3600>()),
            allowance(),
            allowance(),
        )
    };
    FlowPolicy::new(
        UsernamePolicy::ASCII_4_TO_16,
        PasswordSignIn::Enabled,
        mail(),
        mail(),
        mail(),
        EmailCodePolicy::new(
            CodePolicy::new(
                CodeDigits::new::<6>(),
                CodeAttempts::new::<3>(),
                Lifetime::new(TokenTtl::secs::<600>()),
            ),
            allowance(),
        ),
        allowance(),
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
    let ready = migrate_all(&db).await;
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
    let accounts =
        AccountStore::connect(&ready, RegistrationWindow::secs::<3600>()).expect("account store");
    let product = Product::default();
    *product.0.policy.lock().expect("policy") = Some(open_policy());
    let (flows, passwords) = flows_on(&db, &ready, &product, usernames, token_clock).await;
    World {
        db,
        product,
        flows,
        accounts,
        passwords,
    }
}

/// The external flows over `db` (migrated: `ready`), with `product`'s hooks, and their password
/// verifier: a second set on another connection shares the product's state.
async fn flows_on(
    db: &DatabaseConnection,
    ready: &ForgeReady,
    product: &Product,
    usernames: UsernamePolicy,
    token_clock: Arc<dyn TimeSource>,
) -> (ExternalFlows<Product>, CredentialVerifier<UsernamePolicy>) {
    let token_ready = migrate_at(db, token_clock).await;
    let master = MasterKey::generate();
    let accounts =
        AccountStore::connect(ready, RegistrationWindow::secs::<3600>()).expect("account store");
    let tokens = VerificationTokenStore::connect(&token_ready, TokenKeys::derive(&master))
        .expect("token store");
    let cooldowns =
        CooldownStore::connect(ready, CooldownKey::derive(&master)).expect("cooldown store");
    let stores = FlowStores::connect(
        ready,
        RegistrationWindow::secs::<3600>(),
        TokenKeys::derive(&master),
        CooldownKey::derive(&master),
        aster_forge_utils::id::RuntimeId::generate(),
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
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        LoginBackoffPolicy::default(),
        Arc::new(SystemClock),
    );
    let verifier = CredentialVerifier::new(hasher, backoff, UsernamePolicy::ASCII_4_TO_16)
        .await
        .expect("verifier");
    let passwords = verifier.clone();
    let external = ExternalStores::connect(
        db,
        ready,
        accounts,
        tokens,
        cooldowns,
        TaskWakeup::default(),
    )
    .expect("external stores");
    let hooks = Arc::new(product.clone());
    let (account_flows, _worker) = AccountFlows::new(
        stores,
        verifier,
        product.clone(),
        flow_policy(),
        TaskWakeup::default(),
        super::ClaimSteps::new(&external, Arc::clone(&hooks)),
    );
    let flows = ExternalFlows::new(external, account_flows, hooks, usernames);
    let _set = product.0.identities.set(flows.stores.identities.clone());
    (flows, passwords)
}

/// A callback of `provider` taken in the browser that started it (the login flow written as
/// `start_login` writes it, without a driver).
async fn callback(world: &World, provider: ProviderId) -> LoginCallback {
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
                FlowLifetime::from_secs(600).expect("lifetime"),
            )
            .await
    })
    .await
    .expect("login flow");
    world
        .flows
        .begin_callback(&state, BrowserProofs::new(&["other", "browser"]))
        .await
        .expect("callback")
        .expect("the browser that started it")
}

fn profile(subject: &str, email: Option<&str>, verified: bool) -> ExternalAuthProfile {
    ExternalAuthProfile {
        identity_namespace: "https://idp.example".to_owned(),
        subject: subject.to_owned(),
        email: email.map(str::to_owned),
        email_verified: verified,
        display_name: Some("Alice Example".to_owned()),
        preferred_username: Some("alice".to_owned()),
        claim_id: None,
        tenant: None,
    }
}

async fn finish(world: &World, profile: &ExternalAuthProfile) -> ExternalSignIn {
    let callback = callback(world, PROVIDER).await;
    world
        .flows
        .finish_callback(callback, profile, &"callback")
        .await
        .expect("finish")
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
    let signed = finish(&world, &profile("s1", Some("Alice@Mail.example"), true)).await;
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
        finish(&world, &profile("s1", Some("alice@mail.example"), true)).await,
        ExternalSignIn::SignedIn {
            how: SignedInHow::Linked,
            ..
        }
    ));
    let _created = finish(&world, &profile("s2", Some("bob@corp.example"), true)).await;
    assert!(matches!(
        account_by(&world, "bob@corp.example").await.standing(),
        EmailStanding::Proven { .. }
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// No address, an unverified one, a Microsoft or QQ "verified" one, or creation after mail: the
/// mail step, which keeps only an address the provider vouches for. An address an account has:
/// sign in to link (awaiting a claim: ask the administrator). Outside the domain list or
/// registration closed: refused. Nothing is created or linked in any of these.
async fn a_new_identity_is_judged(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let verify =
        |signed: &ExternalSignIn| matches!(signed, ExternalSignIn::VerificationRequired { .. });
    assert!(verify(&finish(&world, &profile("n1", None, false)).await));
    assert!(verify(
        &finish(&world, &profile("n2", Some("n2@mail.example"), false)).await
    ));
    set_policy(&world, |policy| {
        policy.kind = ExternalAuthProviderKind::Microsoft;
    });
    assert!(verify(
        &finish(&world, &profile("n3", Some("n3@mail.example"), true)).await
    ));
    assert_eq!(
        pending_email_of(&world, "n3").await,
        None,
        "m2: the raw verified flag is never kept"
    );
    set_policy(&world, |policy| policy.kind = ExternalAuthProviderKind::Qq);
    assert!(verify(
        &finish(&world, &profile("n3q", Some("n3q@mail.example"), true)).await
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
        &finish(&world, &profile("n4", Some("n4@mail.example"), true)).await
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
        finish(&world, &profile("n5", Some("user5@example.com"), true)).await,
        ExternalSignIn::SignInToLink { .. }
    ));
    assert_eq!(links_of(&world, "n5").await, 0, "O46: nothing is linked");
    let user6 = account_by(&world, "user6@example.com").await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET email_standing = 'awaiting_claim' WHERE id = {}",
            user6.id().get()
        ))
        .await
        .expect("awaiting a claim");
    assert!(matches!(
        finish(&world, &profile("n6", Some("user6@example.com"), true)).await,
        ExternalSignIn::Rejected(ExternalRejection::AskYourAdministrator)
    ));
    set_policy(&world, |policy| {
        policy.allowed_domains = Some(vec!["corp.example".to_owned()]);
    });
    assert!(matches!(
        finish(&world, &profile("n8", Some("n8@mail.example"), true)).await,
        ExternalSignIn::Rejected(ExternalRejection::DomainNotAllowed)
    ));
    set_policy(&world, |policy| {
        policy.allowed_domains = None;
        policy.registration_open = false;
    });
    assert!(matches!(
        finish(&world, &profile("n7", Some("n7@mail.example"), true)).await,
        ExternalSignIn::Rejected(ExternalRejection::RegistrationClosed)
    ));
    assert!(world.product.0.created.lock().expect("created").is_empty());
    for subject in ["n1", "n2", "n3", "n4", "n5", "n6", "n7", "n8"] {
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
    let _created = finish(&world, &profile("l1", Some("carol@mail.example"), true)).await;
    let carol = account_by(&world, "carol@mail.example").await;
    assert_eq!(carol.standing(), EmailStanding::Assumed);
    assert!(
        matches!(
            finish(&world, &profile("l1", None, false)).await,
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
        finish(&world, &profile("l1", Some("carol@mail.example"), true)).await,
        ExternalSignIn::Rejected(ExternalRejection::DomainNotAllowed)
    ));
    set_policy(&world, |policy| policy.allowed_domains = None);
    let _signed = finish(&world, &profile("l1", Some("carol@mail.example"), true)).await;
    assert_eq!(
        account_by(&world, "carol@mail.example").await.standing(),
        EmailStanding::Assumed,
        "O50: verified outside the authoritative domains proves nothing"
    );
    set_policy(&world, |policy| {
        policy.authoritative_domains = vec!["mail.example".to_owned()];
    });
    let _signed = finish(&world, &profile("l1", Some("carla@mail.example"), true)).await;
    assert_eq!(
        account_by(&world, "carol@mail.example").await.standing(),
        EmailStanding::Assumed,
        "O50: an authoritative claim of another address proves nothing"
    );
    let _signed = finish(&world, &profile("l1", Some("carol@mail.example"), true)).await;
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
                &profile("l1", Some("carol@mail.example"), true),
                &"callback"
            )
            .await
            .expect("finish"),
        ExternalSignIn::Rejected(ExternalRejection::LinkedThroughAnotherProvider)
    ));
    set_policy(&world, |policy| policy.enabled = false);
    assert!(matches!(
        finish(&world, &profile("l1", Some("carol@mail.example"), true)).await,
        ExternalSignIn::Rejected(ExternalRejection::ProviderUnavailable)
    ));
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A linked identity of an account that may not sign in: awaiting a claim, disabled, or deleted
/// (O54). `AccountUnavailable`, nothing written.
async fn a_linked_identity_of_an_unavailable_account_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
    let _created = finish(&world, &profile("l1", Some("carol@mail.example"), true)).await;
    let carol = account_by(&world, "carol@mail.example").await;
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET email_standing = 'awaiting_claim', \
             email_proven_at = NULL WHERE id = {}",
            carol.id().get()
        ))
        .await
        .expect("awaiting a claim");
    assert!(
        matches!(
            finish(&world, &profile("l1", Some("carol@mail.example"), true)).await,
            ExternalSignIn::Rejected(ExternalRejection::AccountUnavailable)
        ),
        "awaiting a claim"
    );
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET status = 'disabled' WHERE id = {}",
            carol.id().get()
        ))
        .await
        .expect("disabled");
    assert!(matches!(
        finish(&world, &profile("l1", Some("carol@mail.example"), true)).await,
        ExternalSignIn::Rejected(ExternalRejection::AccountUnavailable)
    ));
    world
        .db
        .execute_sql(&format!(
            "UPDATE aster_forge_auth_accounts SET status = 'active', deleted_at = created_at \
             WHERE id = {}",
            carol.id().get()
        ))
        .await
        .expect("deleted");
    assert!(
        matches!(
            finish(&world, &profile("l1", Some("carol@mail.example"), true)).await,
            ExternalSignIn::Rejected(ExternalRejection::AccountUnavailable)
        ),
        "O54: a deleted account"
    );
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// The creation is its own transaction after the judgement: it locks the provider again and
/// judges again (O47), so a provider closed meanwhile creates nothing.
async fn the_creation_judges_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    *world.product.0.pause.lock().expect("pause") = Some((reached.clone(), release.clone()));
    let callback = callback(&world, PROVIDER).await;
    let create = tokio::spawn({
        let world = world.clone();
        async move {
            world
                .flows
                .finish_callback(
                    callback,
                    &profile("c1", Some("dana@mail.example"), true),
                    &"c1",
                )
                .await
        }
    });
    // Paused in the creation, before its second provider lock.
    reached.notified().await;
    set_policy(&world, |policy| policy.registration_open = false);
    release.notify_one();
    assert!(matches!(
        create.await.expect("create").expect("an answer"),
        ExternalSignIn::Rejected(ExternalRejection::ProviderChanged)
    ));
    assert!(
        world
            .accounts
            .find_by_email_in(
                &world.db,
                &NormalizedEmail::parse("dana@mail.example").expect("email")
            )
            .await
            .expect("find")
            .is_none(),
        "rolled back"
    );
    assert_eq!(links_of(&world, "c1").await, 0);
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

/// The address taken between the judgement and the creation: the creation finds it taken and
/// judges it again with its owner, read under a shared lock (m1): an owner awaiting a claim is
/// the administrator's, an address now outside the domain list is refused.
async fn a_taken_address_is_judged_again(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;
    let (database, db) = backend.open().await;
    let world = Arc::new(world_on(db).await);
    let cases: [(&str, &str, i64, bool, ExternalRejection); 2] = [
        (
            "t1",
            "hal@mail.example",
            3,
            false,
            ExternalRejection::AskYourAdministrator,
        ),
        (
            "t2",
            "ivy@mail.example",
            4,
            true,
            ExternalRejection::DomainNotAllowed,
        ),
    ];
    for (subject, address, owner, close_domains, expected) in cases {
        let flow = callback(&world, PROVIDER).await;
        let scenario = Scenario::new();
        let judged = scenario.arm("external_auth.create.judged").expect("arm");
        let create = scenario.spawn("create", {
            let world = world.clone();
            let claims = profile(subject, Some(address), true);
            async move { world.flows.finish_callback(flow, &claims, &"create").await }
        });
        let paused = judged.reached().await.expect("judged a creation");
        let standing = if close_domains {
            "assumed"
        } else {
            "awaiting_claim"
        };
        world
            .db
            .execute_sql(&format!(
                "UPDATE aster_forge_auth_accounts SET email = '{address}', \
                 email_standing = '{standing}' WHERE id = {owner}"
            ))
            .await
            .expect("the address taken");
        if close_domains {
            set_policy(&world, |policy| {
                policy.allowed_domains = Some(vec!["corp.example".to_owned()]);
            });
        }
        paused.release();
        let answer = create.join().await.expect("create").expect("an answer");
        assert!(
            matches!(answer, ExternalSignIn::Rejected(rejection) if rejection == expected),
            "{subject}: {answer:?}"
        );
        assert_eq!(links_of(&world, subject).await, 0);
        set_policy(&world, |policy| policy.allowed_domains = None);
    }
    world.db.clone().close().await.expect("close");
    database.cleanup().await;
}

/// No free username: the creation tries the claims' name, then names with a suffix (none fit a
/// five-character policy), and answers "try again" with nothing written (O53).
async fn exhausted_usernames_answer_try_again(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_with(db, UsernamePolicy::new(4, 5, "-_"), Arc::new(SystemClock)).await;
    world
        .db
        .execute_sql("UPDATE aster_forge_auth_accounts SET username = 'alice' WHERE id = 1")
        .await
        .expect("alice taken");
    assert!(matches!(
        finish(&world, &profile("u1", Some("erin@mail.example"), true)).await,
        ExternalSignIn::Rejected(ExternalRejection::TryAgain)
    ));
    assert!(world.product.0.created.lock().expect("created").is_empty());
    assert_eq!(links_of(&world, "u1").await, 0);
    world.db.close().await.expect("close");
    database.cleanup().await;
}

/// A callback is taken once, and only in a browser that started it.
async fn a_callback_is_taken_once_in_its_browser(backend: Backend) {
    let (database, db) = backend.open().await;
    let world = world_on(db).await;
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
                    provider: PROVIDER,
                    nonce: None,
                    pkce_verifier: None,
                    redirect_uri: "https://app.example/callback",
                    return_path: "/",
                },
                FlowLifetime::from_secs(600).expect("lifetime"),
            )
            .await
    })
    .await
    .expect("login flow");
    let take = |proofs: &'static [&'static str]| {
        let flows = world.flows.clone();
        let state = state.clone();
        async move {
            flows
                .begin_callback(&state, BrowserProofs::new(proofs))
                .await
                .expect("callback")
                .is_some()
        }
    };
    assert!(!take(&["another browser"]).await);
    assert!(take(&["browser"]).await);
    assert!(!take(&["browser"]).await, "once");
    world.db.close().await.expect("close");
    database.cleanup().await;
}

async fn contract(backend: Backend) {
    Box::pin(a_vouched_address_creates_the_account(backend)).await;
    Box::pin(a_new_identity_is_judged(backend)).await;
    Box::pin(a_linked_identity_is_judged(backend)).await;
    Box::pin(a_linked_identity_of_an_unavailable_account_is_refused(
        backend,
    ))
    .await;
    Box::pin(a_callback_is_taken_once_in_its_browser(backend)).await;
    Box::pin(the_creation_judges_again(backend)).await;
    Box::pin(a_taken_address_is_judged_again(backend)).await;
    Box::pin(exhausted_usernames_answer_try_again(backend)).await;
    Box::pin(mail_step::contract(backend)).await;
    Box::pin(link::contract(backend)).await;
    Box::pin(prepared::contract(backend)).await;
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
    Box::pin(race::a_preparation_changed_after_the_judgement_claims_nothing(Backend::Postgres))
        .await;
    Box::pin(race::an_address_changed_after_the_judgement_claims_nothing(
        Backend::Postgres,
    ))
    .await;
    Box::pin(race::a_preparation_after_the_judgement_creates_nothing(
        Backend::Postgres,
    ))
    .await;
    Box::pin(race::a_link_after_the_snapshot_refuses_the_preparation(
        Backend::Postgres,
    ))
    .await;
    Box::pin(race::a_preparation_after_the_snapshot_creates_nothing(
        Backend::Postgres,
    ))
    .await;
    Box::pin(
        mail_step::a_preparation_after_the_callback_stops_the_mail_step(Backend::Postgres, true),
    )
    .await;
    Box::pin(link::a_preparation_after_the_callback_stops_the_link(
        Backend::Postgres,
        true,
    ))
    .await;
    Box::pin(race::an_identity_linked_meanwhile_signs_in_through_the_link(Backend::Postgres)).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_sign_in() {
    contract(Backend::MySql).await;
    Box::pin(race::two_first_callbacks_create_one_account(Backend::MySql)).await;
    Box::pin(race::a_preparation_changed_after_the_judgement_claims_nothing(Backend::MySql)).await;
    Box::pin(race::an_address_changed_after_the_judgement_claims_nothing(
        Backend::MySql,
    ))
    .await;
    Box::pin(race::a_preparation_after_the_judgement_creates_nothing(
        Backend::MySql,
    ))
    .await;
    Box::pin(race::a_link_after_the_snapshot_refuses_the_preparation(
        Backend::MySql,
    ))
    .await;
    Box::pin(race::a_preparation_after_the_snapshot_creates_nothing(
        Backend::MySql,
    ))
    .await;
    Box::pin(mail_step::a_preparation_after_the_callback_stops_the_mail_step(Backend::MySql, true))
        .await;
    Box::pin(link::a_preparation_after_the_callback_stops_the_link(
        Backend::MySql,
        true,
    ))
    .await;
    Box::pin(race::an_identity_linked_meanwhile_signs_in_through_the_link(Backend::MySql)).await;
}
