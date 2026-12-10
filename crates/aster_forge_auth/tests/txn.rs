//! `AuthConnection` on `SQLite`: the witness's transaction commits on `Ok` and rolls back on
//! `Err` (the error returned unchanged), stages carry the account `AccountStore` locked, and the
//! lent transaction runs the product's statements. The compile-time proofs are the `AuthTxn`
//! doctests.

mod account_support;

use std::sync::Mutex;

use account_support::{hold, seed_accounts};
use aster_forge_auth::accounts::AccountStore;
use aster_forge_auth::stage::{Flow, Mfa, Token};
use aster_forge_auth::{AccountId, AuthConnection, AuthTxn};
use aster_forge_db::DbError;
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db::transaction::{
    Attempt, InTransaction, TransactionEffects, TransactionOutcome, with_transaction,
    with_transaction_effects, with_transaction_effects_retrying, with_transaction_retrying,
};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm::{ConnectOptions, ConnectionTrait as _, Database, DatabaseConnection, Statement};
use sea_orm_migration::{MigrationTrait, MigratorTrait};

const ALICE: AccountId = AccountId::new(7);

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// An in-memory database with the account table, the account [`ALICE`] and a product table of
/// notes, and the account store.
async fn database() -> (DatabaseConnection, AccountStore) {
    // One connection, so every statement sees one in-memory database.
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await.expect("sqlite");
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(aster_forge_auth::accounts::migrations()),
        &MigrationLockOptions::new("aster-forge-auth-witness-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("accounts");
    seed_accounts(&db, &[ALICE]).await;
    db.execute_sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT NOT NULL)")
        .await
        .expect("table");
    (
        db,
        AccountStore::connect(
            &ready,
            aster_forge_auth::accounts::RegistrationWindow::secs::<3600>(),
        )
        .expect("account store"),
    )
}

async fn notes(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT note FROM notes ORDER BY id",
    ))
    .await
    .expect("select")
    .iter()
    .map(|row| row.try_get_by_index::<String>(0).expect("note"))
    .collect()
}

/// A callback error the product defines, kept apart from database errors.
#[derive(Debug, thiserror::Error)]
enum ProductError {
    #[error("refused by the product")]
    Refused,
    #[error("database")]
    Database(#[from] DbError),
}

#[tokio::test]
async fn ok_commits_what_the_callback_wrote() {
    let (db, accounts) = database().await;
    let value = with_transaction(&AuthConnection::new(&db), async |auth| {
        auth.transaction()
            .execute_sql("INSERT INTO notes (id, note) VALUES (7, 'open')")
            .await
            .map_err(DbError::from)?;
        let account = hold(&accounts, auth, ALICE).await;
        assert_eq!(account.auth().account(), ALICE);
        let flow = account.advance::<Flow>();
        flow.auth()
            .transaction()
            .execute_sql("UPDATE notes SET note = 'flow' WHERE id = 7")
            .await
            .map_err(DbError::from)?;
        let token = flow.advance::<Mfa>().advance::<Token>();
        assert_eq!(
            token.auth().account(),
            ALICE,
            "every stage carries the locked account"
        );
        Ok::<_, ProductError>(42)
    })
    .await
    .expect("committed");
    assert_eq!(value, 42);
    assert_eq!(notes(&db).await, ["flow"]);
}

#[tokio::test]
async fn err_rolls_back_and_is_returned_unchanged() {
    let (db, accounts) = database().await;
    let error = with_transaction(&AuthConnection::new(&db), async |auth| {
        auth.transaction()
            .execute_sql("INSERT INTO notes (id, note) VALUES (7, 'rolled back')")
            .await
            .map_err(DbError::from)?;
        let _mfa = hold(&accounts, auth, ALICE).await.advance::<Mfa>();
        Err::<(), _>(ProductError::Refused)
    })
    .await
    .expect_err("the callback refused");
    assert!(matches!(error, ProductError::Refused), "{error:?}");
    assert_eq!(
        notes(&db).await,
        Vec::<String>::new(),
        "nothing was committed"
    );
    // The connection is free again: a later call commits normally.
    with_transaction(&AuthConnection::new(&db), async |auth| {
        auth.transaction()
            .execute_sql("INSERT INTO notes (id, note) VALUES (8, 'next')")
            .await
            .map_err(DbError::from)?;
        Ok::<_, ProductError>(())
    })
    .await
    .expect("committed");
    assert_eq!(notes(&db).await, ["next"]);
}

/// A failed statement inside the callback is the callback's error: the transaction rolls back
/// and the statement before it is not kept.
#[tokio::test]
async fn a_failed_statement_rolls_back_the_whole_callback() {
    let (db, _accounts) = database().await;
    let error = with_transaction(&AuthConnection::new(&db), async |auth| {
        let db = auth.transaction();
        db.execute_sql("INSERT INTO notes (id, note) VALUES (7, 'first')")
            .await
            .map_err(DbError::from)?;
        db.execute_sql("INSERT INTO notes (id, note) VALUES (7, 'duplicate')")
            .await
            .map_err(DbError::from)?;
        Ok::<_, ProductError>(())
    })
    .await
    .expect_err("the duplicate key fails");
    assert!(matches!(error, ProductError::Database(_)), "{error:?}");
    assert_eq!(notes(&db).await, Vec::<String>::new());
}

/// Effects that record how their transaction ended.
struct Recorded<'a> {
    notes: Vec<&'static str>,
    finished: &'a Mutex<Vec<(Vec<&'static str>, TransactionOutcome)>>,
}

impl TransactionEffects for Recorded<'_> {
    async fn finish(self, outcome: TransactionOutcome) {
        self.finished
            .lock()
            .expect("lock")
            .push((self.notes, outcome));
    }
}

/// An account deletion as the products write it: the auth stages and the commit effects share one
/// transaction, so the effects see the outcome of the auth writes.
#[tokio::test]
async fn auth_writes_and_commit_effects_share_one_transaction() {
    let (db, accounts) = database().await;
    let finished = Mutex::new(Vec::new());
    for refuse in [true, false] {
        let effects = Recorded {
            notes: Vec::new(),
            finished: &finished,
        };
        let result =
            with_transaction_effects(&AuthConnection::new(&db), effects, async |auth, effects| {
                auth.transaction()
                    .execute_sql("INSERT INTO notes (id, note) VALUES (7, 'token')")
                    .await
                    .map_err(DbError::from)?;
                effects.notes.push("invalidate");
                let token = hold(&accounts, auth, ALICE).await.advance::<Token>();
                assert_eq!(token.auth().account(), ALICE);
                if refuse {
                    return Err(ProductError::Refused);
                }
                Ok(())
            })
            .await;
        assert_eq!(result.is_err(), refuse);
        assert_eq!(notes(&db).await.len(), usize::from(!refuse));
    }
    assert_eq!(
        *finished.lock().expect("lock"),
        [
            (vec!["invalidate"], TransactionOutcome::RolledBack),
            (vec!["invalidate"], TransactionOutcome::Committed),
        ]
    );
}

/// A product hook a kernel calls at whatever stage it has reached.
trait Hooks {
    fn after_lock<S: Send + Sync>(
        &self,
        auth: &AuthTxn<'_, S>,
    ) -> impl Future<Output = Result<(), ProductError>> + Send;
}

struct ProductHooks;

impl Hooks for ProductHooks {
    async fn after_lock<S: Send + Sync>(&self, auth: &AuthTxn<'_, S>) -> Result<(), ProductError> {
        auth.transaction()
            .execute_sql("UPDATE notes SET note = 'hook' WHERE id = 7")
            .await
            .map_err(DbError::from)?;
        Ok(())
    }
}

/// Every attempt of the retry form opens a new witness at `Open`, and a hook generic over the
/// stage takes it.
#[tokio::test]
async fn every_retry_attempt_opens_a_new_witness() {
    let (db, accounts) = database().await;
    let finished = Mutex::new(Vec::new());
    let config = RetryConfig::deadlock();
    let retryable = |error: &ProductError| matches!(error, ProductError::Refused);
    let hooks = &ProductHooks;
    let accounts = &accounts;
    let mut attempts = 0;
    with_transaction_effects_retrying(
        &AuthConnection::new(&db),
        &config,
        || Recorded {
            notes: Vec::new(),
            finished: &finished,
        },
        |Attempt { txn: auth, .. }| {
            attempts += 1;
            let first = attempts == 1;
            Box::pin(async move {
                auth.transaction()
                    .execute_sql("INSERT INTO notes (id, note) VALUES (7, 'effects')")
                    .await
                    .map_err(DbError::from)?;
                let token = hold(accounts, auth, ALICE).await.advance::<Token>();
                hooks.after_lock(token.auth()).await?;
                if first {
                    return Err(ProductError::Refused);
                }
                Ok(())
            })
        },
        retryable,
    )
    .await
    .expect("second attempt");
    assert_eq!(attempts, 2);
    assert_eq!(finished.lock().expect("lock").len(), 2);
    assert_eq!(notes(&db).await, ["hook"]);
}

/// Effects that own what they hold, as the products' do.
struct Counted(usize);

impl TransactionEffects for Counted {
    async fn finish(self, outcome: TransactionOutcome) {
        assert_eq!((self.0, outcome), (1, TransactionOutcome::Committed));
    }
}

/// Auth transactions that borrow captured state run in spawned tasks and `Send` handlers.
#[tokio::test]
async fn auth_transactions_are_send() {
    let (db, _accounts) = database().await;
    let spawned = db.clone();
    tokio::spawn(async move {
        let label = String::from("spawned");
        let source = AuthConnection::new(&spawned);
        with_transaction(&source, async |auth| {
            insert(&auth.transaction(), 7, &label).await
        })
        .await?;
        with_transaction_effects(&source, Counted(0), async |auth, effects| {
            effects.0 += 1;
            insert(&auth.transaction(), 8, &label).await
        })
        .await
    })
    .await
    .expect("join")
    .expect("committed");
    assert_eq!(notes(&db).await, ["spawned", "spawned"]);
}

/// A kernel step in a background worker: both retry runners, with the hooks borrowed and generic.
#[tokio::test]
async fn retried_auth_transactions_borrow_their_hooks_and_are_send() {
    async fn step<H: Hooks + Sync>(
        db: &DatabaseConnection,
        accounts: &AccountStore,
        hooks: &H,
    ) -> Result<(), ProductError> {
        let source = AuthConnection::new(db);
        let config = RetryConfig::deadlock();
        let label = &String::from("step");
        with_transaction_retrying(
            &source,
            &config,
            |Attempt { txn: auth, .. }| {
                Box::pin(async move { insert(&auth.transaction(), 7, label).await })
            },
            |_| false,
        )
        .await?;
        with_transaction_effects_retrying(
            &source,
            &config,
            || Counted(0),
            |Attempt {
                 txn: auth, effects, ..
             }| {
                Box::pin(async move {
                    effects.0 += 1;
                    let held = hold(accounts, auth, ALICE).await;
                    hooks.after_lock(held.auth()).await
                })
            },
            |_| false,
        )
        .await
    }
    let (db, accounts) = database().await;
    let spawned = db.clone();
    tokio::spawn(async move { step(&spawned, &accounts, &ProductHooks).await })
        .await
        .expect("join")
        .expect("committed");
    assert_eq!(notes(&db).await, ["hook"]);
}

async fn insert(txn: &impl InTransaction, id: i64, note: &str) -> Result<(), ProductError> {
    txn.execute_sql(&format!(
        "INSERT INTO notes (id, note) VALUES ({id}, '{note}')"
    ))
    .await
    .map_err(DbError::from)?;
    Ok(())
}
