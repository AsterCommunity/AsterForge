#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::ExecuteSql as _;
mod commit_outcome;
mod effects;
mod immediate;
mod in_transaction;
mod result_slots;
pub(crate) mod rollback_failure;
mod send;
mod snapshot;
use super::{
    Attempt, RetryRefusal, TransactionOutcome, retry_decision, retry_refusal, rollback,
    with_transaction,
};
use crate::{DbError, connection::DatabaseConfig};
use rollback_failure::{FAILING_COMMIT, FAILING_ROLLBACK};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement, TransactionTrait};
use std::fmt;

async fn sqlite_db() -> DatabaseConnection {
    (DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .open()
    .await
    .expect("sqlite memory database should connect")
    .writer()
    .clone()
}

async fn count_rows(db: &DatabaseConnection) -> i64 {
    let statement = Statement::from_string(
        sea_orm::DbBackend::Sqlite,
        "SELECT COUNT(*) FROM transaction_items",
    );
    let row = db
        .query_one_raw(statement)
        .await
        .expect("count query should succeed")
        .expect("count query should return one row");
    row.try_get_by_index(0).expect("count should decode")
}

#[derive(Debug, PartialEq, Eq)]
enum ProductError {
    Db(String),
    Validation(&'static str),
}

impl From<DbError> for ProductError {
    fn from(value: DbError) -> Self {
        Self::Db(value.to_string())
    }
}

impl fmt::Display for ProductError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(message) => formatter.write_str(message),
            Self::Validation(message) => formatter.write_str(message),
        }
    }
}

#[tokio::test]
async fn with_transaction_commits_successful_callback() {
    let db = sqlite_db().await;
    db.execute_sql("CREATE TABLE transaction_items (id INTEGER PRIMARY KEY);")
        .await
        .expect("table should be created");

    let value = with_transaction(&db, async |txn| {
        txn.execute_sql("INSERT INTO transaction_items (id) VALUES (1);")
            .await
            .map_err(DbError::from)?;
        Ok::<_, DbError>("committed")
    })
    .await
    .expect("transaction should commit");

    assert_eq!(value, "committed");
    assert_eq!(count_rows(&db).await, 1);
}

#[tokio::test]
async fn with_transaction_rolls_back_callback_error() {
    let db = sqlite_db().await;
    db.execute_sql("CREATE TABLE transaction_items (id INTEGER PRIMARY KEY);")
        .await
        .expect("table should be created");

    let error = with_transaction(&db, async |txn| {
        txn.execute_sql("INSERT INTO transaction_items (id) VALUES (1);")
            .await
            .map_err(DbError::from)?;
        Err::<(), _>(DbError::from(sea_orm::DbErr::Custom(
            "forced failure".to_owned(),
        )))
    })
    .await
    .expect_err("callback error should propagate");

    assert!(matches!(error, DbError::Driver(_)));
    assert_eq!(count_rows(&db).await, 0);
}

#[tokio::test]
async fn with_transaction_preserves_product_callback_errors() {
    let db = sqlite_db().await;
    db.execute_sql("CREATE TABLE transaction_items (id INTEGER PRIMARY KEY);")
        .await
        .expect("table should be created");

    let error = with_transaction(&db, async |txn| {
        txn.execute_sql("INSERT INTO transaction_items (id) VALUES (1);")
            .await
            .map_err(DbError::from)
            .map_err(ProductError::from)?;
        Err::<(), _>(ProductError::Validation("business validation failed"))
    })
    .await
    .expect_err("callback error should propagate");

    assert_eq!(
        error,
        ProductError::Validation("business validation failed")
    );
    assert_eq!(count_rows(&db).await, 0);
}

#[tokio::test]
async fn with_transaction_retry_restarts_after_callback_failure() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let db = sqlite_db().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let config = crate::retry::RetryConfig {
        max_retries: 2,
        base_delay: std::time::Duration::from_millis(0),
        max_delay: std::time::Duration::from_millis(0),
        deadline: None,
    };
    let result = {
        let attempts = Arc::clone(&attempts);
        super::with_transaction_retrying(
            &db,
            &config,
            move |_| {
                let attempts = Arc::clone(&attempts);
                Box::pin(async move {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    if attempt < 2 {
                        Err(DbError::from(sea_orm::DbErr::Custom(
                            "temporary failure".to_owned(),
                        )))
                    } else {
                        Ok::<_, DbError>("ok")
                    }
                })
            },
            |error| matches!(error, DbError::Driver(_)),
        )
        .await
    };

    assert_eq!(result.unwrap(), "ok");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[test]
fn retry_decision_jitters_the_backoff_and_respects_the_cap() {
    let config = crate::retry::RetryConfig {
        max_retries: 3,
        base_delay: std::time::Duration::from_millis(100),
        max_delay: std::time::Duration::from_millis(250),
        deadline: None,
    };
    let delays: Vec<_> = (0..64)
        .map(|_| {
            retry_decision(&config, 1, TransactionOutcome::RolledBack, || true)
                .expect("the first attempt retries")
        })
        .collect();
    assert!(
        delays.iter().all(|delay| {
            let ms = delay.as_millis();
            (50..=150).contains(&ms)
        }),
        "attempt 1 is jittered around 100ms: {delays:?}"
    );
    assert!(
        delays
            .iter()
            .any(|delay| *delay != std::time::Duration::from_millis(100)),
        "transaction retries are jittered, not deterministic: {delays:?}"
    );

    for (attempt, bounds) in [(1, 50..=150), (2, 100..=250), (3, 200..=250)] {
        for _ in 0..64 {
            let delay = retry_decision(&config, attempt, TransactionOutcome::RolledBack, || true)
                .expect("within budget");
            let ms = delay.as_millis();
            assert!(
                bounds.contains(&ms),
                "attempt {attempt} produced {ms}ms outside {bounds:?}"
            );
        }
    }

    let zero_max = crate::retry::RetryConfig {
        max_retries: 1,
        base_delay: std::time::Duration::from_millis(100),
        max_delay: std::time::Duration::from_millis(0),
        deadline: None,
    };
    assert_eq!(
        retry_decision(&zero_max, 1, TransactionOutcome::RolledBack, || true),
        Some(std::time::Duration::ZERO)
    );

    let initial_above_max = crate::retry::RetryConfig {
        max_retries: 1,
        base_delay: std::time::Duration::from_secs(1),
        max_delay: std::time::Duration::from_millis(250),
        deadline: None,
    };
    for _ in 0..64 {
        let delay = retry_decision(
            &initial_above_max,
            1,
            TransactionOutcome::RolledBack,
            || true,
        )
        .expect("within budget");
        assert_eq!(delay, std::time::Duration::from_millis(250));
    }
}

#[tokio::test]
async fn with_transaction_retry_zero_budget_runs_callback_once() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let db = sqlite_db().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let config = crate::retry::RetryConfig {
        max_retries: 0,
        base_delay: std::time::Duration::from_millis(0),
        max_delay: std::time::Duration::from_millis(0),
        deadline: None,
    };
    let error = {
        let attempts = attempts.clone();
        super::with_transaction_retrying(
            &db,
            &config,
            move |_| {
                let attempts = attempts.clone();
                Box::pin(async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>(DbError::from(sea_orm::DbErr::Custom(
                        "temporary failure".to_owned(),
                    )))
                })
            },
            |error| matches!(error, DbError::Driver(_)),
        )
        .await
        .unwrap_err()
    };

    assert!(matches!(error, DbError::Driver(_)));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[test]
fn retry_never_replays_an_unknown_commit_and_respects_the_budget() {
    use RetryRefusal::{BudgetSpent, NotRetryable};
    use TransactionOutcome::{CommitOutcomeUnknown, RolledBack};
    assert_eq!(retry_refusal(RolledBack, 1, 3, || true), None);
    assert_eq!(retry_refusal(RolledBack, 3, 3, || true), None);
    assert_eq!(
        retry_refusal(RolledBack, 4, 3, || true),
        Some(BudgetSpent),
        "budget exhausted"
    );
    assert_eq!(
        retry_refusal(RolledBack, 1, 0, || true),
        Some(BudgetSpent),
        "zero budget"
    );
    assert_eq!(
        retry_refusal(RolledBack, 1, 3, || false),
        Some(NotRetryable),
        "not selected"
    );
    assert_eq!(
        retry_refusal(CommitOutcomeUnknown, 1, 3, || true),
        Some(RetryRefusal::CommitOutcomeUnknown),
        "may have committed"
    );
    let consulted = std::cell::Cell::new(0);
    let predicate = || {
        consulted.set(consulted.get() + 1);
        true
    };
    assert_eq!(
        retry_refusal(RolledBack, 4, 3, predicate),
        Some(BudgetSpent)
    );
    assert_eq!(
        retry_refusal(CommitOutcomeUnknown, 1, 3, predicate),
        Some(RetryRefusal::CommitOutcomeUnknown)
    );
    assert_eq!(
        consulted.get(),
        0,
        "the predicate is not consulted when no retry is possible"
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "builds a raw transaction to exercise the rollback helper in isolation"
)]
#[tokio::test]
async fn rollback_helper_discards_pending_changes() {
    let db = sqlite_db().await;
    db.execute_sql("CREATE TABLE transaction_items (id INTEGER PRIMARY KEY);")
        .await
        .expect("table should be created");
    let txn = db.begin().await.expect("transaction should begin");
    txn.execute_sql("INSERT INTO transaction_items (id) VALUES (1);")
        .await
        .expect("insert should succeed");

    rollback(txn).await.expect("rollback should succeed");

    assert_eq!(count_rows(&db).await, 0);
}
#[tokio::test]
async fn diagnostics_preserve_caller_operation_and_redact_callback_errors() {
    use aster_forge_logging::{Instrument, span};
    let db = sqlite_db().await;
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let mut actual_line = 0;
    logs.capture_future(async {
        let parent = span!(TRACE, "product_operation", operation = "quota_claim");
        async {
            actual_line = line!() + 1;
            super::with_transaction(&db, async |_txn| Ok::<_, DbError>(()))
                .await
                .unwrap();
            let error = super::with_transaction(&db, async |_txn| {
                Err::<(), _>(ProductError::Validation("secret-callback-canary"))
            })
            .await
            .unwrap_err();
            assert_eq!(error, ProductError::Validation("secret-callback-canary"));
        }
        .instrument(parent)
        .await;
    })
    .await;
    let text = logs.text();
    let expected = format!("caller_line={actual_line}");
    assert!(text.contains(&expected), "{text}");
    for field in [
        "transaction_id=",
        "operation=quota_claim",
        "phase=begin",
        "phase=callback",
        "phase=commit",
        "outcome=committed",
        "outcome=callback_error_rolled_back",
        "elapsed_ms=",
    ] {
        assert!(text.contains(field), "missing {field}: {text}");
    }
    assert!(!text.contains("secret-callback-canary"), "{text}");
}

#[tokio::test]
async fn dropping_callback_reports_phase_and_rolls_back_without_logging_error() {
    let db = sqlite_db().await;
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    logs.capture_future(async {
        let entered = tokio::sync::Notify::new();
        let mut future = Box::pin(super::with_transaction(&db, async |_txn| {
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
    let text = logs.text();
    assert!(text.contains("phase=callback"), "{text}");
    assert!(text.contains("dropped_outcome_unknown"), "{text}");
    // Dropping must release the only SQLite connection.
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        super::with_transaction(&db, async |_txn| Ok::<_, DbError>(())),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn begin_failure_records_boundary_without_raw_database_error() {
    let db = sqlite_db().await;
    db.close_by_ref().await.unwrap();
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let result = logs
        .capture_future(async {
            super::with_transaction(&db, async |_txn| Ok::<_, DbError>(())).await
        })
        .await;
    assert!(result.is_err());
    let text = logs.text();
    assert!(text.contains("outcome=begin_error"), "{text}");
    assert!(!text.contains("Connection pool closed"), "{text}");
}
#[tokio::test]
async fn deferred_constraint_commit_failure_is_logged_as_a_rollback() {
    let db = sqlite_db().await;
    db.execute_sql("PRAGMA foreign_keys = ON; CREATE TABLE parent (id INTEGER PRIMARY KEY); CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);").await.unwrap();
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let result = logs
        .capture_future(async {
            super::with_transaction(&db, async |txn| {
                txn.execute_sql("INSERT INTO child VALUES (1, 99)")
                    .await
                    .map_err(DbError::from)?;
                Ok::<_, DbError>(())
            })
            .await
        })
        .await;
    assert!(result.is_err());
    let text = logs.text();
    assert!(text.contains("commit_error_rolled_back"), "{text}");
    assert!(!text.contains("INSERT INTO"), "{text}");
    assert!(!text.contains("outcome=committed"), "{text}");
}

#[tokio::test]
async fn rollback_failure_preserves_original_product_error() {
    let db = FAILING_ROLLBACK;
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let result = logs
        .capture_future(async {
            super::with_transaction(&db, async |_txn| {
                Err::<(), _>(ProductError::Validation("secret-callback-canary"))
            })
            .await
        })
        .await;
    assert_eq!(
        result.unwrap_err(),
        ProductError::Validation("secret-callback-canary")
    );
    let text = logs.text();
    assert!(text.contains("callback_error_rollback_failed"), "{text}");
    assert!(!text.contains("secret-callback-canary"), "{text}");
}
#[tokio::test]
async fn retry_begin_failure_records_every_attempt_without_invoking_callback() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let db = sqlite_db().await;
    db.close_by_ref().await.unwrap();
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let predicates = AtomicUsize::new(0);
    let callbacks = AtomicUsize::new(0);
    let config = crate::retry::RetryConfig {
        max_retries: 2,
        base_delay: std::time::Duration::from_millis(0),
        max_delay: std::time::Duration::from_millis(0),
        deadline: None,
    };
    let result = logs
        .capture_future(async {
            super::with_transaction_retrying(
                &db,
                &config,
                |_| {
                    callbacks.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async { Ok::<_, DbError>(()) })
                },
                |_| {
                    predicates.fetch_add(1, Ordering::SeqCst);
                    true
                },
            )
            .await
        })
        .await;
    assert!(result.is_err());
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    assert_eq!(predicates.load(Ordering::SeqCst), 2);
    let text = logs.text();
    for attempt in 1..=3 {
        let attempt = format!("attempt={attempt}");
        let matched = |line: &str| line.contains(&attempt) && line.contains("outcome=begin_error");
        assert!(text.lines().any(matched), "{text}");
    }
    // One decision per failed attempt, at DEBUG, with the inputs it was made from.
    let decisions: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| {
            event.message == "retrying transaction" || event.message == "transaction not retried"
        })
        .collect();
    assert_eq!(decisions.len(), 3, "{text}");
    for (index, decision) in decisions.iter().enumerate() {
        assert_eq!(decision.level, aster_forge_logging::Level::Debug, "{text}");
        assert_eq!(
            decision.field("attempt"),
            Some(format!("{}", index + 1).as_str())
        );
        assert_eq!(decision.field("max_attempts"), Some("3"));
        assert_eq!(decision.field("outcome"), Some("rolled_back"));
    }
    assert_eq!(decisions[0].message, "retrying transaction");
    assert_eq!(decisions[0].field("delay_ms"), Some("0"));
    assert_eq!(decisions[2].message, "transaction not retried");
    assert_eq!(decisions[2].field("reason"), Some("budget_spent"));
    assert!(
        logs.events()
            .iter()
            .all(|event| event.level != aster_forge_logging::Level::Warn),
        "returned failures are not WARN: {text}"
    );
}

#[tokio::test]
async fn retry_commit_unknown_is_never_replayed_even_when_policy_accepts_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let callbacks = AtomicUsize::new(0);
    let config = crate::retry::RetryConfig {
        max_retries: 2,
        base_delay: std::time::Duration::from_millis(0),
        max_delay: std::time::Duration::from_millis(0),
        deadline: None,
    };
    let result = logs
        .capture_future(async {
            super::with_transaction_retrying(
                &FAILING_COMMIT,
                &config,
                |Attempt { .. }| {
                    callbacks.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move { Ok::<_, DbError>(()) })
                },
                |_| true,
            )
            .await
        })
        .await;
    assert!(matches!(result, Err(DbError::CommitOutcomeUnknown(_))));
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    let text = logs.text();
    assert!(text.contains("commit_error_outcome_unknown"), "{text}");
    assert!(text.contains("attempt=1"), "{text}");
    let refused = logs
        .events()
        .into_iter()
        .find(|event| event.message == "transaction not retried")
        .unwrap_or_else(|| panic!("no refusal: {text}"));
    assert_eq!(refused.field("reason"), Some("commit_outcome_unknown"));
    assert_eq!(refused.field("outcome"), Some("commit_outcome_unknown"));
}

/// A deferred key that fails at `COMMIT` is a known rollback on `SQLite` (#575), so a policy that
/// selects it runs the transaction again, each attempt from a clean state.
#[tokio::test]
async fn retry_replays_a_deferred_key_failure_at_commit() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let db = sqlite_db().await;
    db.execute_sql("PRAGMA foreign_keys=ON; CREATE TABLE parent (id INTEGER PRIMARY KEY); CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);").await.unwrap();
    let callbacks = AtomicUsize::new(0);
    let config = crate::retry::RetryConfig {
        max_retries: 2,
        base_delay: std::time::Duration::from_millis(0),
        max_delay: std::time::Duration::from_millis(0),
        deadline: None,
    };
    let result = super::with_transaction_retrying(
        &db,
        &config,
        |Attempt { txn, .. }| {
            callbacks.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                txn.execute_sql("INSERT INTO child VALUES (1,99)")
                    .await
                    .map_err(DbError::from)?;
                Ok::<_, DbError>(())
            })
        },
        |error| error.database_error_kind() == Some(crate::DatabaseErrorKind::ForeignKeyConstraint),
    )
    .await;
    let error = result.expect_err("every attempt fails at commit");
    assert_eq!(error.kind(), crate::DbErrorKind::RolledBack, "{error:?}");
    assert_eq!(
        callbacks.load(Ordering::SeqCst),
        3,
        "a known rollback is replayed up to the budget, which a leftover open transaction would refuse at BEGIN"
    );
}

#[tokio::test]
async fn retry_rollback_failure_retains_callback_error_and_attempt_identity() {
    let db = FAILING_ROLLBACK;
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let config = crate::retry::RetryConfig {
        max_retries: 0,
        base_delay: std::time::Duration::from_millis(0),
        max_delay: std::time::Duration::from_millis(0),
        deadline: None,
    };
    let result = logs
        .capture_future(async {
            super::with_transaction_retrying(
                &db,
                &config,
                |_| {
                    Box::pin(async move {
                        Err::<(), _>(ProductError::Validation("secret-retry-canary"))
                    })
                },
                |_| false,
            )
            .await
        })
        .await;
    assert_eq!(
        result.unwrap_err(),
        ProductError::Validation("secret-retry-canary")
    );
    let text = logs.text();
    assert!(text.contains("callback_error_rollback_failed"), "{text}");
    assert!(text.contains("attempt=1"), "{text}");
    assert!(text.contains("reason=budget_spent"), "{text}");
    assert!(!text.contains("secret-retry-canary"), "{text}");
}

/// `with_transaction` and `with_transaction_effects` are `Send` futures when the source, the
/// callback, its values and the effects are, so a product can run them inside `tokio::spawn`
/// (#688), which does not compile otherwise.
#[tokio::test]
async fn transactions_run_inside_a_spawned_task() {
    struct NoEffects;
    impl super::TransactionEffects for NoEffects {
        async fn finish(self, _outcome: super::TransactionOutcome) {}
    }

    let db = sqlite_db().await;
    let plain = db.clone();
    let value = tokio::spawn(async move {
        with_transaction(&plain, async |txn| {
            txn.execute_sql("SELECT 1;").await.map_err(DbError::from)?;
            Ok::<_, DbError>(1_u8)
        })
        .await
    })
    .await
    .expect("the task")
    .expect("the transaction");
    assert_eq!(value, 1);

    let with_effects = db.clone();
    let value = tokio::spawn(async move {
        super::with_transaction_effects(
            &with_effects,
            NoEffects,
            async |txn, _effects: &mut NoEffects| {
                txn.execute_sql("SELECT 1;").await.map_err(DbError::from)?;
                Ok::<_, DbError>(2_u8)
            },
        )
        .await
    })
    .await
    .expect("the task")
    .expect("the transaction");
    assert_eq!(value, 2);
}
