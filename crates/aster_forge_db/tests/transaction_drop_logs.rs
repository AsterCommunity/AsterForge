//! Dropped transaction boundaries and pending effects log edge-triggered: the first incident of
//! a failure run is WARN, repeats are DEBUG, and the next boundary that completes ends the run
//! with INFO. One test in its own binary so no other transaction finishes can end the runs it
//! asserts on.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::sync::Arc;

use aster_forge_db::transaction::{
    TransactionEffects, TransactionOutcome, with_transaction, with_transaction_effects,
};
use aster_forge_db::{DatabaseConfig, DbError};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

const DROPPED_BOUNDARY: &str = "transaction future dropped before boundary completion";
const DROPPED_BEFORE_END: &str = "transaction effects dropped before the transaction ended; the commit outcome is unknown and \
     the effects were not applied";
const DROPPED_WHILE_APPLYING: &str =
    "transaction effects dropped while being applied; some effects may not have run";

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

fn dropped_levels(logs: &CapturedLogs, message: &str) -> Vec<Level> {
    logs.events()
        .into_iter()
        .filter(|event| event.message == message)
        .map(|event| event.level)
        .collect()
}

fn has_info(logs: &CapturedLogs, message: &str) -> bool {
    logs.events()
        .iter()
        .any(|event| event.level == Level::Info && event.message == message)
}

#[tokio::test]
async fn drop_warnings_are_edge_triggered_and_recover() {
    let opened = DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    }
    .opener()
    .open()
    .await
    .expect("sqlite memory database should open");
    let db = opened.writer().clone();

    macro_rules! drop_pending_transaction {
        () => {{
            let entered = tokio::sync::Notify::new();
            let mut future = Box::pin(with_transaction(&db, async |_txn| {
                entered.notify_one();
                std::future::pending::<()>().await;
                Ok::<_, DbError>(())
            }));
            tokio::select! {
                result = &mut future => panic!("unexpected completion: {result:?}"),
                () = entered.notified() => {}
            }
            drop(future);
        }};
    }

    macro_rules! drop_pending_effects {
        () => {{
            let entered = tokio::sync::Notify::new();
            let effects = Recorder;
            let mut future = Box::pin(with_transaction_effects(
                &db,
                effects,
                async |_txn, effects| {
                    effects.record(1);
                    entered.notify_one();
                    std::future::pending::<()>().await;
                    Ok::<_, DbError>(())
                },
            ));
            tokio::select! {
                result = &mut future => panic!("unexpected completion: {result:?}"),
                () = entered.notified() => {}
            }
            drop(future);
        }};
    }

    macro_rules! drop_while_applying_effects {
        () => {{
            let entered = Arc::new(tokio::sync::Notify::new());
            let effects = StallingEffects {
                entered: Arc::clone(&entered),
            };
            let mut future = Box::pin(with_transaction_effects(
                &db,
                effects,
                async |_txn, _effects| Ok::<_, DbError>(()),
            ));
            tokio::select! {
                result = &mut future => panic!("unexpected completion: {result:?}"),
                () = entered.notified() => {}
            }
            drop(future);
        }};
    }

    // Boundary drops: two in a row log WARN then DEBUG.
    let boundary = CapturedLogs::new();
    boundary
        .capture_future(async {
            drop_pending_transaction!();
            drop_pending_transaction!();
        })
        .await;
    assert_eq!(
        dropped_levels(&boundary, DROPPED_BOUNDARY),
        [Level::Warn, Level::Debug],
        "{}",
        boundary.text()
    );

    // A boundary that finishes ends the run at INFO, and the next drop warns again.
    let boundary_recovery = CapturedLogs::new();
    boundary_recovery
        .capture_future(async {
            with_transaction(&db, async |_txn| Ok::<_, DbError>(()))
                .await
                .expect("commit");
        })
        .await;
    assert!(
        has_info(
            &boundary_recovery,
            "transaction boundary completed after a dropped future"
        ),
        "{}",
        boundary_recovery.text()
    );
    let boundary_after = CapturedLogs::new();
    boundary_after
        .capture_future(async {
            drop_pending_transaction!();
        })
        .await;
    assert_eq!(
        dropped_levels(&boundary_after, DROPPED_BOUNDARY),
        [Level::Warn],
        "{}",
        boundary_after.text()
    );

    // Effects dropped before the transaction ends: WARN then DEBUG, recovery at INFO on a
    // completed effects boundary, then WARN again.
    let before_end = CapturedLogs::new();
    before_end
        .capture_future(async {
            drop_pending_effects!();
            drop_pending_effects!();
        })
        .await;
    assert_eq!(
        dropped_levels(&before_end, DROPPED_BEFORE_END),
        [Level::Warn, Level::Debug],
        "{}",
        before_end.text()
    );
    let before_end_recovery = CapturedLogs::new();
    before_end_recovery
        .capture_future(async {
            with_transaction_effects(&db, Recorder, async |_txn, _effects| Ok::<_, DbError>(()))
                .await
                .expect("commit");
        })
        .await;
    assert!(
        has_info(
            &before_end_recovery,
            "transaction effects completed after a dropped transaction"
        ),
        "{}",
        before_end_recovery.text()
    );
    let before_end_after = CapturedLogs::new();
    before_end_after
        .capture_future(async {
            drop_pending_effects!();
        })
        .await;
    assert_eq!(
        dropped_levels(&before_end_after, DROPPED_BEFORE_END),
        [Level::Warn],
        "{}",
        before_end_after.text()
    );

    // Effects dropped while being applied: WARN then DEBUG, recovery at INFO on a completed
    // effects boundary, then WARN again.
    let applying = CapturedLogs::new();
    applying
        .capture_future(async {
            drop_while_applying_effects!();
            drop_while_applying_effects!();
        })
        .await;
    assert_eq!(
        dropped_levels(&applying, DROPPED_WHILE_APPLYING),
        [Level::Warn, Level::Debug],
        "{}",
        applying.text()
    );
    let applying_recovery = CapturedLogs::new();
    applying_recovery
        .capture_future(async {
            with_transaction_effects(&db, Recorder, async |_txn, _effects| Ok::<_, DbError>(()))
                .await
                .expect("commit");
        })
        .await;
    assert!(
        has_info(
            &applying_recovery,
            "transaction effects finished applying after a dropped effects run"
        ),
        "{}",
        applying_recovery.text()
    );
    let applying_after = CapturedLogs::new();
    applying_after
        .capture_future(async {
            drop_while_applying_effects!();
        })
        .await;
    assert_eq!(
        dropped_levels(&applying_after, DROPPED_WHILE_APPLYING),
        [Level::Warn],
        "{}",
        applying_after.text()
    );
}

/// Minimal effects implementation; the drop tests only need a live `TransactionEffects` value.
struct Recorder;

impl Recorder {
    fn record(&mut self, _item: i64) {}
}

impl TransactionEffects for Recorder {
    async fn finish(self, _outcome: TransactionOutcome) {}
}
