use std::sync::Arc;

use super::{SchemaGap, TableSpec, inspect};
use crate::testing::statement_log::{LoggedStatement, StatementLog};
use crate::{DatabaseConfig, DbHandles, DbQueryKind, ExecuteSql as _};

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
    (db, log)
}

fn spec(table: &'static str, columns: &[&'static str]) -> TableSpec {
    TableSpec {
        table,
        columns: columns.to_vec(),
    }
}

async fn gaps(
    db: &sea_orm::DatabaseConnection,
    tables: &[TableSpec],
) -> crate::Result<Vec<SchemaGap>> {
    inspect(db, tables).await.map(|found| found.gaps)
}

/// Every kind of gap in one query, in the order of the specs; a check of nothing runs none.
#[tokio::test]
async fn one_query_reads_every_table() {
    let (db, log) = logged().await;
    db.writer()
        .execute_sql(
            "CREATE TABLE complete (id integer, \"Name\" text); \
             CREATE TABLE partial (id integer); \
             CREATE VIEW shown AS SELECT id FROM partial;",
        )
        .await
        .expect("fixture");
    log.clear();
    let found = gaps(
        db.writer(),
        &[
            spec("partial", &["a", "id", "b"]),
            spec("absent", &["id"]),
            spec("complete", &["id", "name"]),
            spec("shown", &["id"]),
        ],
    )
    .await
    .expect("check");
    assert_eq!(
        found,
        [
            SchemaGap::Columns {
                table: "partial",
                columns: vec!["a", "b"],
            },
            SchemaGap::Table("absent"),
            SchemaGap::NotATable("shown"),
        ]
    );
    assert_eq!(
        log.take(),
        [LoggedStatement::Succeeded(DbQueryKind::With)],
        "four tables"
    );
    assert_eq!(gaps(db.writer(), &[]).await.expect("check"), []);
    assert_eq!(log.take(), []);
}

/// A view whose own table is gone is a gap, not a failed check.
#[tokio::test]
async fn a_broken_view_is_not_a_table() {
    let (db, _log) = logged().await;
    db.writer()
        .execute_sql("CREATE VIEW broken AS SELECT id FROM gone")
        .await
        .expect("fixture");
    assert_eq!(
        gaps(db.writer(), &[spec("broken", &["id"])])
            .await
            .expect("check"),
        [SchemaGap::NotATable("broken")]
    );
}
