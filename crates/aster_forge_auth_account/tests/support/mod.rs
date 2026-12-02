//! A minimal product for the flow tests: an `accounts` table with a unique
//! `email`, a `mails` outbox table, and [`AccountPorts`] over them.

#![expect(dead_code, reason = "each test binary uses a different subset")]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

use aster_forge_auth::{CredentialVerifier, LoginBackoff, LoginBackoffPolicy, PasswordHashRuntime};
use aster_forge_auth_account::{
    AccountFlowPolicy, AccountFlows, AccountMail, AccountPorts, AccountSnapshot, AccountStatus,
    CredentialRecord, EmailChangeApplied, ExternalAccountFlows, ExternalAccountPorts,
    ExternalFlowPolicy, LoginIdentifier, NormalizedEmail, ProvisionRequest, UsernamePolicy,
};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::external_auth::ExternalAuthFlowStore;
use aster_forge_db::verification::{CodeHashKey, VerificationStore};
use aster_forge_db::{DatabaseConfig, DatabaseErrorKind, connect, database_error_kind};
use aster_forge_db_migration::ForgeMigrator;
use chrono::{DateTime, TimeZone, Utc};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, Statement, Value,
};
use sea_orm_migration::MigratorTrait as _;

pub fn addr(address: &str) -> NormalizedEmail {
    NormalizedEmail::parse(address).unwrap()
}

pub fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
}

/// A settable clock shared by the kernel and the test.
#[derive(Clone)]
pub struct TestClock(Arc<AtomicI64>);

impl TestClock {
    pub fn new() -> Self {
        Self(Arc::new(AtomicI64::new(t0().timestamp_micros())))
    }
    pub fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp_micros(self.0.load(Ordering::SeqCst)).unwrap()
    }
    pub fn advance(&self, seconds: i64) {
        self.0.fetch_add(seconds * 1_000_000, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    pub kind: String,
    pub to: String,
    pub secret: Option<String>,
}

pub struct SqlitePorts {
    pub calls: AtomicUsize,
    pub registration_open: AtomicBool,
    /// Seconds the clock jumps while `lock_account` "waits" for its lock.
    pub lock_wait_seconds: AtomicI64,
    pub change_email_calls: AtomicUsize,
    /// Seconds the clock moves while `confirmed_owner` looks the owner up.
    pub owner_lookup_seconds: AtomicI64,
    /// Seconds the clock moves while `provision_account` creates an account.
    pub provision_seconds: AtomicI64,
    /// For each `lock_account_by_email`: the cooldown rows that existed in
    /// its transaction when the account lock was taken.
    pub cooldowns_at_account_lock: std::sync::Mutex<Vec<i64>>,
    clock: Option<TestClock>,
}

impl SqlitePorts {
    pub fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            registration_open: AtomicBool::new(true),
            lock_wait_seconds: AtomicI64::new(0),
            change_email_calls: AtomicUsize::new(0),
            owner_lookup_seconds: AtomicI64::new(0),
            provision_seconds: AtomicI64::new(0),
            cooldowns_at_account_lock: std::sync::Mutex::new(Vec::new()),
            clock: None,
        }
    }

    /// Simulates waiting for a row lock by moving the clock.
    fn wait_for_lock(&self) {
        if let Some(clock) = &self.clock {
            clock.advance(self.lock_wait_seconds.load(Ordering::SeqCst));
        }
    }

    fn with_clock(clock: TestClock) -> Self {
        Self {
            clock: Some(clock),
            ..Self::new()
        }
    }
}

fn values(items: impl IntoIterator<Item = Value>) -> Vec<Value> {
    items.into_iter().collect()
}

impl SqlitePorts {
    async fn snapshot<C: ConnectionTrait>(
        conn: &C,
        sql: &str,
        value: Value,
    ) -> Result<Option<AccountSnapshot<i64>>, DbErr> {
        let row = conn
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                sql,
                values([value]),
            ))
            .await?;
        row.map(|row| {
            let email: String = row.try_get_by_index(1)?;
            let verified = row.try_get_by_index::<i64>(2)? != 0;
            let active = row.try_get_by_index::<i64>(3)? != 0;
            Ok(AccountSnapshot {
                id: row.try_get_by_index(0)?,
                email: NormalizedEmail::parse(&email)
                    .map_err(|_| DbErr::Custom("stored email is not normalized".into()))?,
                status: match (active, verified) {
                    (false, _) => AccountStatus::Inactive,
                    (true, false) => AccountStatus::EmailUnconfirmed,
                    (true, true) => AccountStatus::EmailConfirmed,
                },
            })
        })
        .transpose()
    }
}

#[async_trait::async_trait]
impl AccountPorts for SqlitePorts {
    type AccountId = i64;
    type Error = DbErr;

    async fn lock_account_by_email(
        &self,
        txn: &DatabaseTransaction,
        email: &NormalizedEmail,
    ) -> Result<Option<AccountSnapshot<i64>>, DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.wait_for_lock();
        let cooldowns = txn
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT COUNT(*) FROM aster_forge_verification_cooldowns",
            ))
            .await?
            .map(|row| row.try_get_by_index::<i64>(0))
            .transpose()?
            .unwrap_or_default();
        self.cooldowns_at_account_lock
            .lock()
            .unwrap()
            .push(cooldowns);
        Self::snapshot(
            txn,
            "SELECT id, email, email_verified, active FROM accounts WHERE email = ?",
            email.as_str().into(),
        )
        .await
    }

    async fn lock_account(
        &self,
        txn: &DatabaseTransaction,
        id: &i64,
    ) -> Result<Option<AccountSnapshot<i64>>, DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.wait_for_lock();
        Self::snapshot(
            txn,
            "SELECT id, email, email_verified, active FROM accounts WHERE id = ?",
            (*id).into(),
        )
        .await
    }

    async fn confirmed_owner(
        &self,
        txn: &DatabaseTransaction,
        email: &NormalizedEmail,
    ) -> Result<Option<i64>, DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(clock) = &self.clock {
            clock.advance(self.owner_lookup_seconds.load(Ordering::SeqCst));
        }
        txn.query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT id FROM accounts WHERE email = ? AND email_verified = 1",
            values([email.as_str().into()]),
        ))
        .await?
        .map(|row| row.try_get_by_index(0))
        .transpose()
    }

    async fn mark_email_verified(&self, txn: &DatabaseTransaction, id: &i64) -> Result<(), DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        txn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "UPDATE accounts SET email_verified = 1 WHERE id = ?",
            values([(*id).into()]),
        ))
        .await
        .map(drop)
    }

    async fn change_email(
        &self,
        txn: &DatabaseTransaction,
        id: &i64,
        new_email: &NormalizedEmail,
    ) -> Result<EmailChangeApplied, DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.change_email_calls.fetch_add(1, Ordering::SeqCst);
        match txn
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE accounts SET email = ?, email_verified = 1 WHERE id = ?",
                values([new_email.as_str().into(), (*id).into()]),
            ))
            .await
        {
            Ok(_) => Ok(EmailChangeApplied::Changed),
            Err(error)
                if database_error_kind(&error) == Some(DatabaseErrorKind::UniqueConstraint) =>
            {
                Ok(EmailChangeApplied::AddressTaken)
            }
            Err(error) => Err(error),
        }
    }

    async fn set_password_hash(
        &self,
        txn: &DatabaseTransaction,
        id: &i64,
        password_hash: &str,
    ) -> Result<(), DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        txn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "UPDATE accounts SET password_hash = ?, sessions_revoked = sessions_revoked + 1 \
             WHERE id = ?",
            values([password_hash.into(), (*id).into()]),
        ))
        .await
        .map(drop)
    }

    async fn enqueue_mail(
        &self,
        txn: &DatabaseTransaction,
        mail: AccountMail<'_>,
    ) -> Result<(), DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let secret = match &mail {
            AccountMail::Activation { secret, .. }
            | AccountMail::PasswordReset { secret, .. }
            | AccountMail::EmailChangeConfirmation { secret, .. }
            | AccountMail::ExternalEmailVerification { secret, .. } => Some((*secret).to_string()),
            AccountMail::EmailCode { code, .. } => Some((*code).to_string()),
            AccountMail::EmailChanged { new_email, .. } => Some(new_email.as_str().to_string()),
            _ => None,
        };
        txn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO mails (kind, recipient, secret) VALUES (?, ?, ?)",
            values([mail.kind().into(), mail.to().as_str().into(), secret.into()]),
        ))
        .await
        .map(drop)
    }
}

#[async_trait::async_trait]
impl ExternalAccountPorts for SqlitePorts {
    async fn provision_account(
        &self,
        txn: &DatabaseTransaction,
        request: &ProvisionRequest<'_>,
    ) -> Result<Option<i64>, DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(clock) = &self.clock {
            clock.advance(self.provision_seconds.load(Ordering::SeqCst));
        }
        if !self.registration_open.load(Ordering::SeqCst) {
            return Ok(None);
        }
        // Taken usernames get suffixed candidates under the same policy.
        let mut candidate = request.username.cloned();
        for attempt in 0..5 {
            let inserted = txn
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "INSERT INTO accounts (email, username, email_verified, active) \
                     VALUES (?, ?, 1, 1)",
                    values([
                        request.email.as_str().into(),
                        candidate.as_ref().map(|u| u.as_str().to_string()).into(),
                    ]),
                ))
                .await;
            match inserted {
                // The id of this insert, read from its own result.
                Ok(result) => return Ok(Some(i64::try_from(result.last_insert_id()).unwrap())),
                Err(error)
                    if database_error_kind(&error) == Some(DatabaseErrorKind::UniqueConstraint)
                        && candidate.is_some() =>
                {
                    candidate = request.username.and_then(|base| {
                        UsernamePolicy::ASCII_4_TO_16.with_suffix(base, &format!("{attempt}x"))
                    });
                }
                Err(error) => return Err(error),
            }
        }
        Err(DbErr::Custom("no free username candidate".to_owned()))
    }

    async fn find_credentials(
        &self,
        db: &DatabaseConnection,
        identifier: &LoginIdentifier,
    ) -> Result<Option<CredentialRecord<i64>>, DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let column = match identifier {
            LoginIdentifier::Email(_) => "email",
            LoginIdentifier::Username(_) => "username",
        };
        db.query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            format!("SELECT id, password_hash, {column} FROM accounts WHERE {column} = ?"),
            values([identifier.canonical().into()]),
        ))
        .await?
        .map(|row| {
            Ok(CredentialRecord {
                id: row.try_get_by_index(0)?,
                password_hash: row.try_get_by_index(1)?,
                login: row.try_get_by_index(2)?,
            })
        })
        .transpose()
    }
}

pub struct Product {
    pub db: DatabaseConnection,
    pub flows: AccountFlows<SqlitePorts>,
    pub external: ExternalAccountFlows<SqlitePorts, aster_forge_auth::FixedClock>,
    /// The verifier local sign-in would use; the external kernel shares it.
    pub credentials: CredentialVerifier<aster_forge_auth::FixedClock>,
    pub clock: TestClock,
}

pub fn cheap_hasher() -> PasswordHashRuntime {
    PasswordHashRuntime::with_policy(
        2,
        PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(8, 1, 1, 32).unwrap(),
            PasswordHashVerificationLimits::new(64, 1, 1, 32).unwrap(),
        )
        .unwrap(),
    )
    .unwrap()
}

pub async fn product() -> Product {
    product_with(AccountFlowPolicy::default()).await
}

pub async fn product_with(policy: AccountFlowPolicy) -> Product {
    let db = connect(&DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .await
    .unwrap();
    db.execute_unprepared(
        "CREATE TABLE accounts (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, \
         username TEXT UNIQUE, \
         email_verified INTEGER NOT NULL, active INTEGER NOT NULL, password_hash TEXT, \
         sessions_revoked INTEGER NOT NULL DEFAULT 0); \
         CREATE TABLE mails (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, \
         recipient TEXT NOT NULL, secret TEXT);",
    )
    .await
    .unwrap();
    // The Forge tables, created by Forge's own migrations.
    ForgeMigrator::up(&db, None).await.unwrap();
    let clock = TestClock::new();
    let backoff = LoginBackoff::with_clock(
        Arc::new(aster_forge_cache::MemoryCache::new(3_600)),
        "test:login",
        LoginBackoffPolicy::new(3, 900, 2, 60).unwrap(),
        aster_forge_auth::FixedClock::new(t0().timestamp()),
    );
    let credentials =
        CredentialVerifier::new(cheap_hasher(), backoff, UsernamePolicy::ASCII_4_TO_16)
            .await
            .unwrap();
    let store = VerificationStore::connect(&db, CodeHashKey::new(vec![7_u8; 32]).unwrap())
        .await
        .unwrap();
    let identities = ExternalAuthFlowStore::connect(&db).await.unwrap();
    let external = ExternalAccountFlows::with_clock(
        db.clone(),
        SqlitePorts::with_clock(clock.clone()),
        credentials.clone(),
        store.clone(),
        identities,
        ExternalFlowPolicy::default(),
        {
            let clock = clock.clone();
            move || clock.now()
        },
    );
    let flows = AccountFlows::with_clock(
        db.clone(),
        SqlitePorts::with_clock(clock.clone()),
        cheap_hasher(),
        store,
        policy,
        {
            let clock = clock.clone();
            move || clock.now()
        },
    );
    Product {
        db,
        flows,
        external,
        credentials,
        clock,
    }
}

impl Product {
    pub async fn add_account(&self, id: i64, email: &str, verified: bool, active: bool) {
        self.db
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "INSERT INTO accounts (id, email, email_verified, active) VALUES (?, ?, ?, ?)",
                values([
                    id.into(),
                    email.into(),
                    i64::from(verified).into(),
                    i64::from(active).into(),
                ]),
            ))
            .await
            .unwrap();
    }

    pub async fn set_active(&self, id: i64, active: bool) {
        self.db
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE accounts SET active = ? WHERE id = ?",
                values([i64::from(active).into(), id.into()]),
            ))
            .await
            .unwrap();
    }

    pub async fn set_email(&self, id: i64, email: &str, verified: bool) {
        self.db
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE accounts SET email = ?, email_verified = ? WHERE id = ?",
                values([email.into(), i64::from(verified).into(), id.into()]),
            ))
            .await
            .unwrap();
    }

    pub async fn set_username(&self, id: i64, username: &str) {
        self.db
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE accounts SET username = ? WHERE id = ?",
                values([username.into(), id.into()]),
            ))
            .await
            .unwrap();
    }

    pub async fn username(&self, id: i64) -> Option<String> {
        self.db
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "SELECT username FROM accounts WHERE id = ?",
                values([id.into()]),
            ))
            .await
            .unwrap()
            .and_then(|row| row.try_get_by_index(0).unwrap())
    }

    pub async fn account(&self, id: i64) -> Option<(String, bool, Option<String>, i64)> {
        self.db
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "SELECT email, email_verified, password_hash, sessions_revoked FROM accounts \
                 WHERE id = ?",
                values([id.into()]),
            ))
            .await
            .unwrap()
            .map(|row| {
                (
                    row.try_get_by_index(0).unwrap(),
                    row.try_get_by_index::<i64>(1).unwrap() != 0,
                    row.try_get_by_index(2).unwrap(),
                    row.try_get_by_index(3).unwrap(),
                )
            })
    }

    pub async fn mails(&self) -> Vec<Mail> {
        self.db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT kind, recipient, secret FROM mails ORDER BY id",
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| Mail {
                kind: row.try_get_by_index(0).unwrap(),
                to: row.try_get_by_index(1).unwrap(),
                secret: row.try_get_by_index(2).unwrap(),
            })
            .collect()
    }

    /// The last mail's secret of `kind`.
    pub async fn last_secret(&self, kind: &str) -> String {
        self.mails()
            .await
            .into_iter()
            .rev()
            .find(|mail| mail.kind == kind)
            .and_then(|mail| mail.secret)
            .unwrap_or_else(|| panic!("no {kind} mail"))
    }

    pub async fn set_password(&self, id: i64, password: &str) {
        let hash = cheap_hasher().hash_password(password).await.unwrap();
        self.db
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE accounts SET password_hash = ? WHERE id = ?",
                values([hash.into(), id.into()]),
            ))
            .await
            .unwrap();
    }

    pub async fn account_count(&self) -> i64 {
        self.db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT COUNT(*) FROM accounts",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap()
    }

    pub fn external_calls(&self) -> usize {
        self.external.ports().calls.load(Ordering::SeqCst)
    }

    pub fn port_calls(&self) -> usize {
        self.flows.ports().calls.load(Ordering::SeqCst)
    }
}
