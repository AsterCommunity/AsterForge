//! `with_effects`: effects are applied exactly once with the real outcome.

use super::super::test_support::fail_commit;
use super::super::{
    Attempt, TransactionEffects, TransactionOutcome, with_effects, with_effects_retry,
};
use super::rollback_failure::{FAILING_COMMIT, FAILING_ROLLBACK};
use super::{ProductError, count_rows, sqlite_db};
use crate::DbError;
use crate::ExecuteSql as _;
use sea_orm::{ConnectionTrait, DatabaseConnection};
use std::sync::{Arc, Mutex};

/// One `finish` call as observed by the test.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finished {
    items: Vec<i64>,
    outcome: TransactionOutcome,
}

/// Records items during the transaction and the `finish` call afterwards.
struct Recorder {
    items: Vec<i64>,
    sink: Arc<Mutex<Vec<Finished>>>,
}

impl Recorder {
    fn new() -> (Self, Arc<Mutex<Vec<Finished>>>) {
        let sink = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                items: Vec::new(),
                sink: Arc::clone(&sink),
            },
            sink,
        )
    }

    fn record(&mut self, item: i64) {
        self.items.push(item);
    }
}

impl TransactionEffects for Recorder {
    async fn finish(self, outcome: TransactionOutcome) {
        self.sink.lock().expect("sink lock").push(Finished {
            items: self.items,
            outcome,
        });
    }
}

fn finished(sink: &Arc<Mutex<Vec<Finished>>>) -> Vec<Finished> {
    sink.lock().expect("sink lock").clone()
}

async fn items_db() -> DatabaseConnection {
    let db = sqlite_db().await;
    db.execute_sql("CREATE TABLE transaction_items (id INTEGER PRIMARY KEY);")
        .await
        .expect("table should be created");
    db
}

/// A domain step that composes into the caller's transaction.
async fn insert_on<C: ConnectionTrait>(
    txn: &C,
    effects: &mut Recorder,
    id: i64,
) -> Result<(), DbError> {
    txn.execute_sql(&format!(
        "INSERT INTO transaction_items (id) VALUES ({id});"
    ))
    .await
    .map_err(DbError::from)?;
    effects.record(id);
    Ok(())
}

#[tokio::test]
async fn commit_applies_effects_once_with_committed_outcome() {
    let db = items_db().await;
    let (effects, sink) = Recorder::new();

    let value = with_effects(&db, effects, async |txn, effects| {
        insert_on(txn, effects, 1).await?;
        Ok::<_, DbError>("done")
    })
    .await
    .expect("transaction should commit");

    assert_eq!(value, "done");
    assert_eq!(count_rows(&db).await, 1);
    assert_eq!(
        finished(&sink),
        vec![Finished {
            items: vec![1],
            outcome: TransactionOutcome::Committed
        }]
    );
}

#[tokio::test]
async fn callback_error_keeps_effects_recorded_before_it_and_reports_rollback() {
    let db = items_db().await;
    let (effects, sink) = Recorder::new();

    let error = with_effects(&db, effects, async |txn, effects| {
        insert_on(txn, effects, 1)
            .await
            .map_err(ProductError::from)?;
        Err::<(), _>(ProductError::Validation("rejected after the write"))
    })
    .await
    .expect_err("callback error should propagate");

    assert_eq!(error, ProductError::Validation("rejected after the write"));
    assert_eq!(count_rows(&db).await, 0);
    assert_eq!(
        finished(&sink),
        vec![Finished {
            items: vec![1],
            outcome: TransactionOutcome::RolledBack
        }]
    );
}

#[tokio::test]
async fn unknown_commit_outcome_still_applies_effects_and_returns_the_unknown_error() {
    let db = sqlite_db().await;
    db.execute_sql(
        "PRAGMA foreign_keys = ON; CREATE TABLE parent (id INTEGER PRIMARY KEY); \
         CREATE TABLE child (id INTEGER PRIMARY KEY, \
             parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);",
    )
    .await
    .expect("schema should be created");
    let (effects, sink) = Recorder::new();

    let error = with_effects(&db, effects, async |txn, effects| {
        txn.execute_sql("INSERT INTO child VALUES (7, 99)")
            .await
            .map_err(DbError::from)?;
        effects.record(7);
        Ok::<_, DbError>(())
    })
    .await
    .expect_err("deferred constraint must fail the commit");

    assert!(error.commit_outcome_is_unknown(), "{error:?}");
    assert_eq!(
        finished(&sink),
        vec![Finished {
            items: vec![7],
            outcome: TransactionOutcome::CommitOutcomeUnknown
        }]
    );
}

#[tokio::test]
async fn unclassified_commit_failure_is_reported_to_effects_as_unknown() {
    let (effects, sink) = Recorder::new();
    let error = with_effects(&FAILING_COMMIT, effects, async |_txn, effects| {
        effects.record(3);
        Ok::<_, DbError>(())
    })
    .await
    .expect_err("scripted commit failure should propagate");

    assert!(error.commit_outcome_is_unknown());
    assert_eq!(
        finished(&sink),
        vec![Finished {
            items: vec![3],
            outcome: TransactionOutcome::CommitOutcomeUnknown
        }]
    );
}

#[tokio::test]
async fn begin_failure_reports_rollback_without_running_the_callback() {
    let db = items_db().await;
    db.close_by_ref().await.expect("pool should close");
    let (effects, sink) = Recorder::new();
    let mut ran = false;

    let error = with_effects(&db, effects, async |_txn, effects| {
        ran = true;
        effects.record(1);
        Ok::<_, DbError>(())
    })
    .await
    .expect_err("begin on a closed pool should fail");

    assert!(!ran, "callback must not run without a transaction");
    assert!(!error.commit_outcome_is_unknown());
    assert_eq!(
        finished(&sink),
        vec![Finished {
            items: vec![],
            outcome: TransactionOutcome::RolledBack
        }]
    );
}

#[tokio::test]
async fn rollback_failure_keeps_the_callback_error_and_reports_rollback() {
    let (effects, sink) = Recorder::new();
    let error = with_effects(&FAILING_ROLLBACK, effects, async |_txn, effects| {
        effects.record(5);
        Err::<(), _>(ProductError::Validation("original failure"))
    })
    .await
    .expect_err("callback error should propagate");

    assert_eq!(error, ProductError::Validation("original failure"));
    assert_eq!(
        finished(&sink),
        vec![Finished {
            items: vec![5],
            outcome: TransactionOutcome::RolledBack
        }]
    );
}

#[tokio::test]
async fn composed_steps_share_one_transaction_and_one_collector() {
    let db = items_db().await;

    // A later failure undoes every composed step.
    let (effects, sink) = Recorder::new();
    let error = with_effects(&db, effects, async |txn, effects| {
        insert_on(txn, effects, 1).await?;
        insert_on(txn, effects, 2).await?;
        // Duplicate primary key: the third step fails.
        insert_on(txn, effects, 1).await
    })
    .await
    .expect_err("duplicate key should fail the third step");
    assert!(!error.commit_outcome_is_unknown());
    assert_eq!(count_rows(&db).await, 0);
    assert_eq!(
        finished(&sink),
        vec![Finished {
            items: vec![1, 2],
            outcome: TransactionOutcome::RolledBack
        }]
    );

    // Without the failure every step commits together.
    let (effects, sink) = Recorder::new();
    with_effects(&db, effects, async |txn, effects| {
        insert_on(txn, effects, 1).await?;
        insert_on(txn, effects, 2).await
    })
    .await
    .expect("both steps should commit");
    assert_eq!(count_rows(&db).await, 2);
    assert_eq!(
        finished(&sink),
        vec![Finished {
            items: vec![1, 2],
            outcome: TransactionOutcome::Committed
        }]
    );
}

#[tokio::test]
async fn dropping_before_the_transaction_ends_logs_and_skips_effects() {
    let db = items_db().await;
    let (effects, sink) = Recorder::new();
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    logs.capture_future(async {
        let entered = tokio::sync::Notify::new();
        let mut future = Box::pin(with_effects(&db, effects, async |_txn, effects| {
            effects.record(1);
            entered.notify_one();
            std::future::pending::<()>().await;
            Ok::<_, DbError>(())
        }));
        tokio::select! {
            result = &mut future => panic!("unexpected completion: {result:?}"),
            () = entered.notified() => {}
        }
        drop(future);
    })
    .await;

    assert!(finished(&sink).is_empty(), "finish must not run");
    let text = logs.text();
    assert!(
        text.contains("transaction effects dropped before the transaction ended"),
        "{text}"
    );
    // The dropped transaction released the single SQLite writer connection.
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        with_effects(&db, Recorder::new().0, async |_txn, _effects| {
            Ok::<_, DbError>(())
        }),
    )
    .await
    .expect("connection should be released")
    .expect("a later transaction should commit");
}

/// Effects whose `finish` never completes after signalling that it started.
struct StallingEffects {
    entered: Arc<tokio::sync::Notify>,
}

impl TransactionEffects for StallingEffects {
    async fn finish(self, _outcome: TransactionOutcome) {
        self.entered.notify_one();
        std::future::pending::<()>().await;
    }
}

#[tokio::test]
async fn dropping_while_effects_are_applied_logs_the_outcome() {
    let db = items_db().await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    logs.capture_future(async {
        let effects = StallingEffects {
            entered: Arc::clone(&entered),
        };
        let mut future = Box::pin(with_effects(&db, effects, async |txn, _effects| {
            txn.execute_sql("INSERT INTO transaction_items (id) VALUES (1);")
                .await
                .map_err(DbError::from)
        }));
        tokio::select! {
            result = &mut future => panic!("unexpected completion: {result:?}"),
            () = entered.notified() => {}
        }
        drop(future);
    })
    .await;

    // The commit happened before finish started.
    assert_eq!(count_rows(&db).await, 1);
    let text = logs.text();
    let dropped = logs
        .events()
        .into_iter()
        .find(|event| {
            event
                .message
                .starts_with("transaction effects dropped while being applied")
        })
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(dropped.field("outcome"), Some("committed"), "{text}");
}

#[tokio::test]
async fn diagnostics_record_the_caller_and_outcome() {
    let db = items_db().await;
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let mut caller_line = 0;
    logs.capture_future(async {
        caller_line = line!() + 1;
        with_effects(&db, Recorder::new().0, async |_txn, _effects| {
            Ok::<_, DbError>(())
        })
        .await
        .expect("transaction should commit");
    })
    .await;
    let text = logs.text();
    assert!(
        text.contains(&format!("caller_line={caller_line}")),
        "{text}"
    );
    assert!(text.contains("db_transaction"), "{text}");
    assert!(text.contains("outcome=committed"), "{text}");
}

#[test]
fn the_returned_future_is_send_for_send_inputs() {
    fn assert_send<T: Send>(_: &T) {}
    let db = sea_orm::DatabaseConnection::default();
    let future = with_effects(&db, Recorder::new().0, async |_txn, _effects| {
        Ok::<_, DbError>(())
    });
    assert_send(&future);
}

fn retry_config(max_retries: u32) -> crate::retry::RetryConfig {
    crate::retry::RetryConfig {
        max_retries,
        base_delay_ms: 0,
        max_delay_ms: 0,
        deadline: None,
    }
}

#[tokio::test]
async fn retry_finishes_every_attempt_with_its_own_outcome() {
    let db = items_db().await;
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut next_id = 0;

    let value = with_effects_retry(
        &db,
        &retry_config(3),
        || Recorder {
            items: Vec::new(),
            sink: Arc::clone(&sink),
        },
        |Attempt { txn, effects, .. }| {
            next_id += 1;
            let id = next_id;
            Box::pin(async move {
                insert_on(txn, effects, id).await?;
                if id < 3 {
                    return Err(DbError::from(sea_orm::DbErr::Custom(
                        "transient".to_owned(),
                    )));
                }
                Ok::<_, DbError>(id)
            })
        },
        |error| matches!(error, DbError::Driver(_)),
    )
    .await
    .expect("the third attempt should commit");

    assert_eq!(value, 3);
    assert_eq!(
        count_rows(&db).await,
        1,
        "only the committed attempt persists"
    );
    assert_eq!(
        finished(&sink),
        vec![
            Finished {
                items: vec![1],
                outcome: TransactionOutcome::RolledBack
            },
            Finished {
                items: vec![2],
                outcome: TransactionOutcome::RolledBack
            },
            Finished {
                items: vec![3],
                outcome: TransactionOutcome::Committed
            },
        ],
        "effects of rolled-back attempts never merge into the committed one"
    );
}

#[tokio::test]
async fn retry_exhausted_returns_the_last_error_after_finishing_each_attempt() {
    let db = items_db().await;
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut attempts = 0;

    let error = with_effects_retry(
        &db,
        &retry_config(1),
        || Recorder {
            items: Vec::new(),
            sink: Arc::clone(&sink),
        },
        |Attempt { txn, effects, .. }| {
            attempts += 1;
            let id = attempts;
            Box::pin(async move {
                insert_on(txn, effects, id).await?;
                Err::<(), _>(DbError::from(sea_orm::DbErr::Custom(format!(
                    "attempt {id}"
                ))))
            })
        },
        |_| true,
    )
    .await
    .expect_err("the budget is exhausted");

    assert_eq!(attempts, 2);
    assert!(
        matches!(&error, DbError::Driver(driver) if driver.driver().to_string().contains("attempt 2")),
        "{error:?}"
    );
    assert_eq!(count_rows(&db).await, 0);
    assert_eq!(
        finished(&sink)
            .iter()
            .map(|finished| finished.outcome)
            .collect::<Vec<_>>(),
        vec![TransactionOutcome::RolledBack; 2]
    );
}

#[tokio::test]
async fn retry_does_not_rerun_errors_the_product_did_not_select() {
    let db = items_db().await;
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut attempts = 0;

    let error = with_effects_retry(
        &db,
        &retry_config(3),
        || Recorder {
            items: Vec::new(),
            sink: Arc::clone(&sink),
        },
        |_| {
            attempts += 1;
            Box::pin(async { Err::<(), _>(ProductError::Validation("not retryable")) })
        },
        |error| matches!(error, ProductError::Db(_)),
    )
    .await
    .expect_err("validation errors are final");

    assert_eq!(error, ProductError::Validation("not retryable"));
    assert_eq!(attempts, 1);
    assert_eq!(finished(&sink).len(), 1);
}

#[tokio::test]
async fn retry_never_replays_an_unknown_commit() {
    let db = items_db().await;
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut attempts = 0;

    let error = with_effects_retry(
        &db,
        &retry_config(3),
        || Recorder {
            items: Vec::new(),
            sink: Arc::clone(&sink),
        },
        |Attempt { txn, effects, .. }| {
            attempts += 1;
            let id = attempts;
            Box::pin(async move {
                insert_on(txn, effects, id).await?;
                fail_commit(txn).await
            })
        },
        |_| true,
    )
    .await
    .expect_err("the commit fails");

    assert!(error.commit_outcome_is_unknown(), "{error:?}");
    assert_eq!(
        attempts, 1,
        "a transaction that may have committed is not replayed"
    );
    assert_eq!(
        finished(&sink),
        vec![Finished {
            items: vec![1],
            outcome: TransactionOutcome::CommitOutcomeUnknown
        }]
    );
}

#[tokio::test]
async fn injected_commit_failure_reports_an_unknown_outcome_and_can_repeat() {
    let db = items_db().await;
    for id in 1..=2 {
        let (effects, sink) = Recorder::new();
        let error = with_effects(&db, effects, async |txn, effects| {
            insert_on(txn, effects, id).await?;
            fail_commit(txn).await
        })
        .await
        .expect_err("the injected commit failure must surface");

        assert!(
            matches!(error, DbError::CommitOutcomeUnknown(_)),
            "{error:?}"
        );
        assert_eq!(
            finished(&sink),
            vec![Finished {
                items: vec![id],
                outcome: TransactionOutcome::CommitOutcomeUnknown
            }]
        );
    }
    // The server rolled back; the injection left no product rows or schema behind.
    assert_eq!(count_rows(&db).await, 0);
    with_effects(&db, Recorder::new().0, async |txn, effects| {
        insert_on(txn, effects, 9).await
    })
    .await
    .expect("a later transaction on the same connection commits normally");
    assert_eq!(count_rows(&db).await, 1);
}

#[tokio::test]
async fn injected_commit_failure_refuses_disabled_sqlite_foreign_keys() {
    let db = items_db().await;
    db.execute_sql("PRAGMA foreign_keys=OFF;")
        .await
        .expect("pragma should apply");

    let error = super::super::with_transaction(&db, async |txn| fail_commit(txn).await)
        .await
        .expect_err("injection would silently commit without foreign keys");

    assert!(
        matches!(&error, DbError::Driver(driver) if driver.driver().to_string().contains("foreign_keys")),
        "{error:?}"
    );
    assert!(!error.commit_outcome_is_unknown());
}
