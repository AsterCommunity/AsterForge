//! A minimal product for the flow tests: an `accounts` table with a unique
//! `email`, a `mails` outbox table, and [`AccountPorts`] over them.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use aster_forge_auth::PasswordHashRuntime;
use aster_forge_auth_account::{
    AccountFlowPolicy, AccountFlows, AccountMail, AccountPorts, AccountSnapshot, EmailChangeApplied,
};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_db::verification::{
    create_verification_cooldowns_table, create_verification_tokens_table,
};
use aster_forge_db::{DatabaseConfig, DatabaseErrorKind, connect, database_error_kind};
use chrono::{DateTime, TimeZone, Utc};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, Statement, Value,
};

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
            Ok(AccountSnapshot {
                id: row.try_get_by_index(0)?,
                email: row.try_get_by_index(1)?,
                email_verified: row.try_get_by_index::<i64>(2)? != 0,
                active: row.try_get_by_index::<i64>(3)? != 0,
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
        email: &str,
    ) -> Result<Option<AccountSnapshot<i64>>, DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Self::snapshot(
            txn,
            "SELECT id, email, email_verified, active FROM accounts WHERE email = ?",
            email.into(),
        )
        .await
    }

    async fn lock_account(
        &self,
        txn: &DatabaseTransaction,
        id: &i64,
    ) -> Result<Option<AccountSnapshot<i64>>, DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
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
        email: &str,
    ) -> Result<Option<i64>, DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        txn.query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT id FROM accounts WHERE email = ? AND email_verified = 1",
            values([email.into()]),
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
        new_email: &str,
    ) -> Result<EmailChangeApplied, DbErr> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match txn
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE accounts SET email = ?, email_verified = 1 WHERE id = ?",
                values([new_email.into(), (*id).into()]),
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
            | AccountMail::EmailChangeConfirmation { secret, .. } => Some((*secret).to_string()),
            AccountMail::EmailCode { code, .. } => Some((*code).to_string()),
            AccountMail::EmailChanged { new_email, .. } => Some((*new_email).to_string()),
            _ => None,
        };
        txn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO mails (kind, recipient, secret) VALUES (?, ?, ?)",
            values([mail.kind().into(), mail.to().into(), secret.into()]),
        ))
        .await
        .map(drop)
    }
}

pub struct Product {
    pub db: DatabaseConnection,
    pub flows: AccountFlows<SqlitePorts>,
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
         email_verified INTEGER NOT NULL, active INTEGER NOT NULL, password_hash TEXT, \
         sessions_revoked INTEGER NOT NULL DEFAULT 0); \
         CREATE TABLE mails (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, \
         recipient TEXT NOT NULL, secret TEXT);",
    )
    .await
    .unwrap();
    db.execute(&create_verification_tokens_table(DbBackend::Sqlite))
        .await
        .unwrap();
    db.execute(&create_verification_cooldowns_table(DbBackend::Sqlite))
        .await
        .unwrap();
    let clock = TestClock::new();
    let flows = AccountFlows::with_clock(
        db.clone(),
        SqlitePorts {
            calls: AtomicUsize::new(0),
        },
        cheap_hasher(),
        policy,
        {
            let clock = clock.clone();
            move || clock.now()
        },
    )
    .unwrap();
    Product { db, flows, clock }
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

    pub fn port_calls(&self) -> usize {
        self.flows.ports().calls.load(Ordering::SeqCst)
    }
}
