use std::sync::Arc;

use super::LoggedStatement::{Failed, Succeeded};
use super::StatementLog;
use crate::{DatabaseConfig, DbError, DbHandles, DbQueryKind, ExecuteSql as _};

async fn logged() -> (DbHandles, Arc<StatementLog>) {
    let log = Arc::new(StatementLog::default());
    let db = (DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .connect()
    .metrics(log.clone())
    .open()
    .await
    .expect("open")
    .attach_reader()
    .await
    .expect("attach the reader");
    db.writer()
        .execute_sql("CREATE TABLE items (id integer primary key)")
        .await
        .expect("create");
    log.clear();
    (db, log)
}

#[tokio::test]
async fn it_keeps_kind_order_and_outcome_until_taken() {
    let (db, log) = logged().await;
    for (sql, succeeds) in [
        ("INSERT INTO items (id) VALUES (1)", true),
        ("INSERT INTO items (id) VALUES (1)", false),
        ("SELECT id FROM items", true),
    ] {
        assert_eq!(
            db.writer().execute_sql(sql).await.is_ok(),
            succeeds,
            "{sql}"
        );
    }
    assert_eq!(
        log.take(),
        [
            Succeeded(DbQueryKind::Insert),
            Failed(DbQueryKind::Insert),
            Succeeded(DbQueryKind::Select),
        ]
    );
    assert_eq!(log.take(), []);
}

/// What the module documentation says the log misses: a transaction's own statements are there,
/// its `BEGIN` and `COMMIT` are not, and SQL run unprepared is there only with the recorder.
#[tokio::test]
async fn transaction_control_and_unrecorded_unprepared_sql_are_missing() {
    let (db, log) = logged().await;
    crate::transaction::with_transaction(db.writer(), async |txn| {
        txn.execute_sql("INSERT INTO items (id) VALUES (1)").await?;
        Ok::<_, DbError>(())
    })
    .await
    .expect("commit");
    assert_eq!(log.take(), [Succeeded(DbQueryKind::Insert)]);

    let script = "DELETE FROM items; DELETE FROM items";
    db.writer()
        .execute_unprepared_sql(script, None)
        .await
        .expect("unrecorded");
    assert_eq!(log.take(), []);
    db.writer()
        .execute_unprepared_sql(script, Some(log.as_ref()))
        .await
        .expect("recorded");
    assert_eq!(log.take(), [Succeeded(DbQueryKind::Delete)]);
}
