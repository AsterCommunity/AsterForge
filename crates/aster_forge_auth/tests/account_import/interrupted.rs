//! An import stopped at any of its steps (the process killed, the connection dropped) leaves either
//! nothing or the full copy, and a rerun completes it, the id counter included.

use aster_forge_auth::accounts::import::AccountImportOutcome;
use aster_forge_db::interleave::{InterleaveError, Scenario};

use super::*;

/// The steps, in order: inside the copy's transaction after emptying and after inserting, then
/// after the commit (on `MySQL` the counter is raised only after it).
const STEPS: [(&str, bool); 3] = [
    ("account_import.emptied", false),
    ("account_import.copied", false),
    ("account_import.committed", true),
];

/// Stops the import at each step in turn, on a legacy table whose two newest users were deleted;
/// the transaction's steps leave no account, the commit leaves all, and a rerun copies again and
/// moves the counter past the high-water mark either way.
pub(super) async fn an_import_stopped_at_any_step_completes_on_a_rerun(backend: Backend) {
    for (step, committed) in STEPS {
        let (database, db) = open(backend, Shape::Drive).await;
        seed_counted(&db, &["anna", "bert", "carl", "dora", "emil"]).await;
        execute(&db, &format!("DELETE FROM {USERS} WHERE id > 3")).await;

        let scenario = Scenario::new();
        let point = scenario.arm(step).expect("arm");
        let task_db = db.clone();
        let stopped = scenario.spawn("import", async move {
            import(Shape::Drive)
                .run(&SchemaManager::new(&task_db))
                .await
        });
        let paused = point.reached().await.expect("the import reaches the step");
        stopped.abort();
        drop(paused);
        assert!(matches!(
            stopped.join().await,
            Err(InterleaveError::TaskCancelled { .. })
        ));
        point.disarm();
        assert_eq!(
            account_rows(&db).await,
            if committed { 3 } else { 0 },
            "stopped at {step}"
        );

        let outcome = import(Shape::Drive)
            .run(&SchemaManager::new(&db))
            .await
            .expect("the rerun");
        assert_eq!(
            outcome,
            AccountImportOutcome::Copied {
                accounts: 3,
                next_id: 6
            },
            "rerun after {step}"
        );
        let store = store(&db).await;
        assert_eq!(
            register(&store, &db, "frida").await.id().get(),
            6,
            "the counter after {step}"
        );
        close(database, db).await;
    }
}
