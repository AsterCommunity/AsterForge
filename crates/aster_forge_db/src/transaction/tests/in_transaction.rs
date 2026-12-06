//! A [`TransactionRef`] runs statements in the transaction it borrows: they see that
//! transaction's uncommitted writes, and persist exactly when its owner commits.

use super::super::{InTransaction, TransactionRef, with_transaction};
use crate::DbError;
use crate::ExecuteSql as _;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};

async fn database() -> DatabaseConnection {
    let db = super::sqlite_db().await;
    db.execute_sql("CREATE TABLE lent_items (id INTEGER PRIMARY KEY);")
        .await
        .expect("table should be created");
    db
}

/// An `_in` method as the stores write it.
async fn insert_in(txn: &impl InTransaction, id: i64) -> Result<(), DbError> {
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO lent_items (id) VALUES (?)",
        [id.into()],
    ))
    .await
    .map(|_| ())
    .map_err(DbError::from)
}

async fn ids<C: ConnectionTrait>(db: &C) -> Vec<i64> {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        "SELECT id FROM lent_items ORDER BY id",
    ))
    .await
    .expect("select")
    .iter()
    .map(|row| row.try_get_by_index(0).expect("id"))
    .collect()
}

#[tokio::test]
async fn lent_statements_run_in_the_borrowed_transaction() {
    let db = database().await;

    let seen = with_transaction(&db, async |txn| {
        insert_in(txn, 1).await?;
        let lent = TransactionRef::new(txn);
        insert_in(&lent, 2).await?;
        lent.execute_sql("INSERT INTO lent_items (id) VALUES (3)")
            .await
            .map_err(DbError::from)?;
        let one = lent
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT COUNT(*) FROM lent_items",
            ))
            .await
            .map_err(DbError::from)?
            .map(|row| row.try_get_by_index::<i64>(0))
            .transpose()
            .map_err(DbError::from)?;
        assert_eq!(lent.get_database_backend(), DbBackend::Sqlite);
        assert_eq!(
            one,
            Some(3),
            "the lent handle sees the owner's uncommitted writes"
        );
        Ok::<_, DbError>(ids(&lent).await)
    })
    .await
    .expect("committed");

    assert_eq!(seen, [1, 2, 3]);
    assert_eq!(
        ids(&db).await,
        [1, 2, 3],
        "the owner's commit persisted them"
    );
}

#[tokio::test]
async fn lent_statements_roll_back_with_the_owner() {
    let db = database().await;

    let error = with_transaction(&db, async |txn| {
        insert_in(&TransactionRef::new(txn), 1).await?;
        Err::<(), _>(DbError::from(sea_orm::DbErr::Custom(
            "the owner rolls back".to_owned(),
        )))
    })
    .await
    .expect_err("rolled back");

    assert!(matches!(error, DbError::Driver(_)), "{error:?}");
    assert_eq!(ids(&db).await, Vec::<i64>::new());
}
