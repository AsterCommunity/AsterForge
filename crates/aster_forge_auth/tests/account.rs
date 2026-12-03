//! `with_auth_transaction` on `SQLite`: the witness's transaction commits on `Ok` and rolls back on
//! `Err` (the error returned unchanged), stages carry the locked account, and the lent
//! transaction runs the product's statements. The compile-time proofs are the `AuthTxn`
//! doctests.

use aster_forge_auth::stage::{Flow, Mfa, Token};
use aster_forge_auth::{AccountId, with_auth_transaction};
use aster_forge_db::DbError;
use sea_orm::{ConnectOptions, ConnectionTrait as _, Database, DatabaseConnection, Statement};

const ALICE: AccountId = AccountId::new(7);

async fn database() -> DatabaseConnection {
    // One connection, so every statement sees one in-memory database.
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await.expect("sqlite");
    db.execute_unprepared("CREATE TABLE accounts (id INTEGER PRIMARY KEY, note TEXT NOT NULL)")
        .await
        .expect("table");
    db
}

async fn notes(db: &DatabaseConnection) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT note FROM accounts ORDER BY id",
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
    let db = database().await;
    let value = with_auth_transaction(&db, async |auth| {
        auth.transaction()
            .execute_unprepared("INSERT INTO accounts (id, note) VALUES (7, 'open')")
            .await
            .map_err(DbError::from)?;
        let account = auth.account_locked(ALICE);
        assert_eq!(account.account(), ALICE);
        let flow = account.advance::<Flow>();
        flow.transaction()
            .execute_unprepared("UPDATE accounts SET note = 'flow' WHERE id = 7")
            .await
            .map_err(DbError::from)?;
        let token = flow.advance::<Mfa>().advance::<Token>();
        assert_eq!(
            token.account(),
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
    let db = database().await;
    let error = with_auth_transaction(&db, async |auth| {
        auth.transaction()
            .execute_unprepared("INSERT INTO accounts (id, note) VALUES (7, 'rolled back')")
            .await
            .map_err(DbError::from)?;
        let _mfa = auth.account_locked(ALICE).advance::<Mfa>();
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
    with_auth_transaction(&db, async |auth| {
        auth.transaction()
            .execute_unprepared("INSERT INTO accounts (id, note) VALUES (8, 'next')")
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
    let db = database().await;
    let error = with_auth_transaction(&db, async |auth| {
        let db = auth.transaction();
        db.execute_unprepared("INSERT INTO accounts (id, note) VALUES (7, 'first')")
            .await
            .map_err(DbError::from)?;
        db.execute_unprepared("INSERT INTO accounts (id, note) VALUES (7, 'duplicate')")
            .await
            .map_err(DbError::from)?;
        Ok::<_, ProductError>(())
    })
    .await
    .expect_err("the duplicate key fails");
    assert!(matches!(error, ProductError::Database(_)), "{error:?}");
    assert_eq!(notes(&db).await, Vec::<String>::new());
}
