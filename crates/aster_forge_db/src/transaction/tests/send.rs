//! Boundaries whose callback borrows captured state run in spawned tasks, so they stay `Send`
//! whatever decides the callback's argument (#477). `with_effects_retry` is not here: its callback
//! may not borrow captured state in a `Send` future (#483).

use super::super::{
    TransactionEffects, TransactionOutcome, with_effects, with_transaction, with_transaction_retry,
};
use super::sqlite_db;
use crate::retry::RetryConfig;
use crate::{DbError, ExecuteSql as _};

struct Nothing;

impl TransactionEffects for Nothing {
    async fn finish(self, _outcome: TransactionOutcome) {}
}

async fn select(txn: &sea_orm::DatabaseTransaction, sql: &str) -> crate::Result<usize> {
    txn.execute_sql(sql).await.map_err(DbError::from)?;
    Ok(sql.len())
}

#[tokio::test]
async fn boundaries_that_borrow_captured_state_are_send() {
    let db = sqlite_db().await;
    let lengths = tokio::spawn(async move {
        let sql = String::from("SELECT 1");
        let plain = with_transaction(&db, async |txn| select(txn, &sql).await).await?;
        let effects = with_effects(&db, Nothing, async |txn, _| select(txn, &sql).await).await?;
        let config = RetryConfig::deadlock();
        let retried = with_transaction_retry(
            &db,
            &config,
            |txn| {
                let sql = sql.clone();
                Box::pin(async move { select(txn, &sql).await })
            },
            |_: &DbError| false,
        )
        .await?;
        Ok::<_, DbError>([plain, effects, retried])
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(lengths, [8; 3]);
}
