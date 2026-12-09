//! `ForgeReady::missing_tables` on `SQLite`: it asks the database, not the verified set, and a
//! name that resolves to anything is not missing. `PostgreSQL` and `MySQL` are in
//! `tests/forge_store_backends.rs`.

use std::sync::Arc;

use aster_forge_utils::time::SystemClock;

use super::{COOLDOWNS, TOKENS, Tokens, execute, memory, ready_for};
use crate::clock::Clock;
use crate::schema::{ForgeStore as _, verify};

/// A table the proof did not verify is not missing; a name with nothing behind it is, in the
/// order asked, twice when asked twice.
#[tokio::test]
async fn it_reads_the_database_not_the_verified_set() {
    let db = memory().await;
    execute(&db, TOKENS).await;
    execute(&db, COOLDOWNS).await;
    let ready = ready_for(&db, Tokens::tables()).await;
    assert_eq!(ready.tables().len(), 1, "the proof verified t_tokens alone");
    assert_eq!(
        ready
            .missing_tables(&["t_absent", "t_cooldowns", "t_tokens", "t_gone", "t_absent"])
            .await
            .expect("the catalog"),
        ["t_absent", "t_gone", "t_absent"]
    );
    assert_eq!(
        ready
            .missing_tables(&["t_cooldowns", "t_tokens"])
            .await
            .expect("the catalog"),
        Vec::<&str>::new()
    );
}

/// A view or a temporary table of that name is not missing on `SQLite`; an index of that name is
/// (`pragma_table_list` lists no indexes).
#[tokio::test]
async fn views_and_temporary_tables_are_present_and_indexes_missing() {
    let db = memory().await;
    execute(&db, TOKENS).await;
    execute(
        &db,
        "CREATE VIEW t_view AS SELECT id FROM t_tokens; \
         CREATE TEMP TABLE t_temp (id integer); \
         CREATE INDEX t_index ON t_tokens (id);",
    )
    .await;
    let ready = ready_for(&db, Tokens::tables()).await;
    assert_eq!(
        ready
            .missing_tables(&["t_view", "t_temp", "t_index", "t_absent"])
            .await
            .expect("the catalog"),
        ["t_index", "t_absent"]
    );
}

/// No names, no query: a closed pool still answers. With names, the closed pool's failure is a
/// `DbError` whose text has no driver text.
#[tokio::test]
async fn no_names_run_no_query_and_a_failed_query_is_an_error() {
    let db = memory().await;
    let ready = verify(&db, Vec::new(), Clock::new(Arc::new(SystemClock)))
        .await
        .expect("nothing to verify");
    db.clone().close().await.expect("close");
    assert_eq!(
        ready.missing_tables(&[]).await.expect("no query"),
        Vec::<&str>::new()
    );
    let error = ready
        .missing_tables(&["t_tokens"])
        .await
        .expect_err("the pool is closed");
    let text = error.to_string();
    assert!(!text.contains("t_tokens"), "{text}");
}
