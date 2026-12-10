//! Boundaries whose callback borrows the caller's state run in spawned tasks, so they stay `Send`
//! whatever decides the callback's argument (#477, #483).

use super::super::{
    Attempt, TransactionEffects, TransactionOutcome, with_transaction, with_transaction_effects,
    with_transaction_effects_retrying, with_transaction_retrying,
};
use super::sqlite_db;
use crate::retry::RetryConfig;
use crate::{DbError, ExecuteSql as _};

struct Nothing;

impl TransactionEffects for Nothing {
    async fn finish(self, _outcome: TransactionOutcome) {}
}

/// Effects that borrow the caller's state.
struct Borrowing<'a>(&'a str);

impl TransactionEffects for Borrowing<'_> {
    async fn finish(self, outcome: TransactionOutcome) {
        assert_eq!((self.0, outcome), ("owner", TransactionOutcome::Committed));
    }
}

/// Not `Clone`: every attempt borrows it.
struct Store(String);

async fn select(txn: &sea_orm::DatabaseTransaction, store: &Store) -> crate::Result<usize> {
    txn.execute_sql(&store.0).await.map_err(DbError::from)?;
    Ok(store.0.len())
}

#[tokio::test]
async fn boundaries_that_borrow_the_callers_state_are_send() {
    let db = sqlite_db().await;
    let lengths = tokio::spawn(async move {
        let (store, owner) = (&Store("SELECT 1".to_owned()), &String::from("owner"));
        let config = RetryConfig::deadlock();
        let plain = with_transaction(&db, async |txn| select(txn, store).await).await?;
        let effects =
            with_transaction_effects(&db, Nothing, async |txn, _| select(txn, store).await).await?;
        let retried = with_transaction_retrying(
            &db,
            &config,
            |Attempt { txn, .. }| Box::pin(async move { select(txn, store).await }),
            |_: &DbError| false,
        )
        .await?;
        let retried_effects = with_transaction_effects_retrying(
            &db,
            &config,
            || Borrowing(owner),
            |Attempt { txn, effects, .. }| {
                Box::pin(async move {
                    assert_eq!(effects.0, owner);
                    select(txn, store).await
                })
            },
            |_: &DbError| false,
        )
        .await?;
        Ok::<_, DbError>([plain, effects, retried, retried_effects])
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(lengths, [8; 4]);
}
