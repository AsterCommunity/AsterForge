#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{
    RuntimeTempDirError, RuntimeTempScopeProblem, StartupCoordinator, StartupPhaseFailurePolicy,
    StartupPhaseStatus, create_runtime_temp_dir_guard, ensure_runtime_temp_dir,
};
use crate::PhasePanicked;

static TEMP_ID: AtomicU64 = AtomicU64::new(0);

#[tokio::test]
async fn ensure_runtime_temp_dir_creates_runtime_namespace() {
    let root = std::env::temp_dir().join(format!(
        "aster-forge-runtime-dirs-{}-{}",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let root = root.to_string_lossy().to_string();

    let runtime_dir = ensure_runtime_temp_dir(&root)
        .await
        .expect("runtime temp dir should be created");

    assert_eq!(
        runtime_dir,
        aster_forge_utils::paths::runtime_temp_dir(&root)
    );
    assert!(Path::new(&runtime_dir).is_dir());
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn create_runtime_temp_dir_guard_creates_scope_local_directory_and_cleans_on_drop() {
    let root = std::env::temp_dir().join(format!(
        "aster-forge-runtime-guard-{}-{}",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let root = root.to_string_lossy().to_string();
    let guarded_path;

    {
        let guard = create_runtime_temp_dir_guard(&root, "thumbnail", "test runtime temp dir")
            .await
            .expect("runtime temp dir guard should be created");
        guarded_path = guard.path().to_path_buf();

        assert!(guarded_path.is_dir());
        assert!(guarded_path.starts_with(aster_forge_utils::paths::runtime_temp_dir(&root)));
        assert!(guarded_path.parent().is_some_and(|parent| {
            parent.ends_with(aster_forge_utils::paths::join_path(
                &aster_forge_utils::paths::runtime_temp_dir(&root),
                "thumbnail",
            ))
        }));
    }

    assert!(!guarded_path.exists());
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn create_runtime_temp_dir_guard_rejects_path_like_scope() {
    let Err(error) = create_runtime_temp_dir_guard("target/tmp", "../bad", "test").await else {
        panic!("path-like scope should be rejected");
    };

    assert!(matches!(
        error,
        RuntimeTempDirError::InvalidScope {
            problem: RuntimeTempScopeProblem::InvalidCharacter
        }
    ));
    assert!(!error.to_string().contains("bad"), "{error}");
    let Err(error) = create_runtime_temp_dir_guard("target/tmp", "", "test").await else {
        panic!("an empty scope should be rejected");
    };
    assert!(matches!(
        error,
        RuntimeTempDirError::InvalidScope {
            problem: RuntimeTempScopeProblem::Empty
        }
    ));
}

#[tokio::test]
async fn startup_coordinator_runs_required_phases_in_order() {
    let mut coordinator = StartupCoordinator::default();
    coordinator
        .phase(
            "product",
            "database",
            StartupPhaseFailurePolicy::Required,
            || async { Ok(()) },
        )
        .phase(
            "product",
            "cache",
            StartupPhaseFailurePolicy::Required,
            || async { Ok(()) },
        );

    let report = coordinator
        .run(&tokio_util::sync::CancellationToken::new())
        .await;

    assert!(!report.has_failures());
    assert!(!report.aborted());
    assert_eq!(report.phases[0].name, "database");
    assert_eq!(report.phases[1].name, "cache");
}

#[derive(Debug, thiserror::Error)]
#[error("test database unavailable")]
struct TestDatabaseError {
    #[source]
    source: std::io::Error,
}

fn connect_test_database() -> Result<(), TestDatabaseError> {
    Err(TestDatabaseError {
        source: std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
    })
}

#[tokio::test]
async fn startup_coordinator_aborts_after_required_failure() {
    let mut coordinator = StartupCoordinator::default();
    coordinator
        .phase(
            "product",
            "database",
            StartupPhaseFailurePolicy::Required,
            || async {
                connect_test_database()?;
                Ok(())
            },
        )
        .phase(
            "product",
            "cache",
            StartupPhaseFailurePolicy::Required,
            || async { Ok(()) },
        );

    let report = coordinator
        .run(&tokio_util::sync::CancellationToken::new())
        .await;

    assert!(report.has_failures());
    assert!(report.aborted());
    assert_eq!(report.phases.len(), 1);
    let StartupPhaseStatus::Failed(error) = &report.phases[0].status else {
        panic!("required phase should fail");
    };
    // The phase returned its typed error with `?`; the report keeps the type and its chain.
    let error = error
        .downcast_ref::<TestDatabaseError>()
        .expect("report keeps the original error type");
    assert_eq!(error.source.kind(), std::io::ErrorKind::ConnectionRefused);
    assert!(
        std::error::Error::source(error)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .is_some()
    );
}

#[tokio::test]
async fn startup_coordinator_continues_after_optional_failure() {
    let mut coordinator = StartupCoordinator::default();
    coordinator
        .phase(
            "product",
            "metrics",
            StartupPhaseFailurePolicy::Optional,
            || async { Err("prometheus unavailable".into()) },
        )
        .phase(
            "product",
            "database",
            StartupPhaseFailurePolicy::Required,
            || async { Ok(()) },
        );

    let report = coordinator
        .run(&tokio_util::sync::CancellationToken::new())
        .await;

    assert!(report.has_failures());
    assert!(!report.aborted());
    assert_eq!(report.phases.len(), 2);
    assert!(matches!(
        &report.phases[0].status,
        StartupPhaseStatus::SkippedAfterFailure(error)
            if error.to_string() == "prometheus unavailable"
    ));
    assert!(report.phases[1].status.is_success());
}

#[tokio::test]
async fn startup_coordinator_records_panics_as_typed_errors() {
    let mut coordinator = StartupCoordinator::default();
    coordinator.phase(
        "product",
        "database",
        StartupPhaseFailurePolicy::Required,
        || async { panic!("startup hook failed") },
    );

    let report = coordinator
        .run(&tokio_util::sync::CancellationToken::new())
        .await;

    assert!(report.aborted());
    assert!(
        report.phases[0]
            .status
            .error()
            .is_some_and(<dyn std::error::Error + Send + Sync>::is::<PhasePanicked>)
    );
}

#[tokio::test]
async fn dropping_the_run_future_aborts_the_running_phase_task() {
    struct MarkDrop(Arc<AtomicBool>);
    impl Drop for MarkDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut coordinator = StartupCoordinator::default();
    coordinator.phase("product", "hangs", StartupPhaseFailurePolicy::Required, {
        let dropped = Arc::clone(&dropped);
        let entered = Arc::clone(&entered);
        move || {
            let guard = MarkDrop(Arc::clone(&dropped));
            let entered = Arc::clone(&entered);
            async move {
                let _guard = guard;
                entered.notify_one();
                std::future::pending::<Result<(), crate::PhaseError>>().await
            }
        }
    });
    let shutdown = tokio_util::sync::CancellationToken::new();
    let mut run_future = Box::pin(coordinator.run(&shutdown));
    tokio::select! {
        () = entered.notified() => {}
        report = run_future.as_mut() => panic!("run finished before the phase hung: {report:?}"),
    }
    // Drop the polled run future: the spawned phase task must be aborted, not detached.
    drop(run_future);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !dropped.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dropping the run future aborts the running phase task");
}

#[tokio::test]
async fn a_pre_cancelled_token_skips_phase_constructors() {
    let constructed = Arc::new(AtomicBool::new(false));
    let mut coordinator = StartupCoordinator::default();
    coordinator.phase(
        "product",
        "constructs",
        StartupPhaseFailurePolicy::Required,
        {
            let constructed = Arc::clone(&constructed);
            move || {
                constructed.store(true, Ordering::SeqCst);
                async { Ok(()) }
            }
        },
    );
    let shutdown = tokio_util::sync::CancellationToken::new();
    shutdown.cancel();

    let report = coordinator.run(&shutdown).await;

    assert!(report.was_cancelled());
    assert!(report.phases.is_empty());
    assert!(
        !constructed.load(Ordering::SeqCst),
        "a cancelled startup must not call the next phase constructor"
    );
}

#[tokio::test]
async fn a_completed_future_destructor_panic_follows_the_phase_failure_policy() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("destructor panic after the phase completed");
        }
    }
    struct CompletesHoldingGuard {
        _guard: PanicOnDrop,
    }
    impl std::future::Future for CompletesHoldingGuard {
        type Output = Result<(), crate::PhaseError>;
        fn poll(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    let mut optional = StartupCoordinator::default();
    optional
        .phase(
            "product",
            "optional",
            StartupPhaseFailurePolicy::Optional,
            || CompletesHoldingGuard {
                _guard: PanicOnDrop,
            },
        )
        .phase(
            "product",
            "next",
            StartupPhaseFailurePolicy::Required,
            || async { Ok(()) },
        );
    let report = optional
        .run(&tokio_util::sync::CancellationToken::new())
        .await;
    assert!(!report.was_cancelled());
    assert!(!report.aborted());
    assert_eq!(report.phases.len(), 2);
    assert!(matches!(
        &report.phases[0].status,
        StartupPhaseStatus::SkippedAfterFailure(error)
            if error.as_ref().is::<PhasePanicked>()
    ));
    assert!(report.phases[1].status.is_success());

    let mut required = StartupCoordinator::default();
    required.phase(
        "product",
        "required",
        StartupPhaseFailurePolicy::Required,
        || CompletesHoldingGuard {
            _guard: PanicOnDrop,
        },
    );
    let report = required
        .run(&tokio_util::sync::CancellationToken::new())
        .await;
    assert!(!report.was_cancelled());
    assert!(report.aborted());
    assert!(matches!(
        &report.phases[0].status,
        StartupPhaseStatus::Failed(error) if error.as_ref().is::<PhasePanicked>()
    ));
}

#[tokio::test]
async fn cancellation_isolates_a_phase_destructor_panic() {
    // The phase future owns a guard that panics when dropped: when the cancellation
    // drops the hung future, the destructor panic must stay isolated in the phase task
    // instead of unwinding through the coordinator and skipping component cleanup. The
    // trigger cancels only after the phase signalled that it is hung inside the
    // coordinator's select, so the drop path is deterministic.
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("destructor panic while the cancellation drops the phase");
        }
    }

    let hang_opened = Arc::new(tokio::sync::Notify::new());
    let cancel_now = Arc::new(tokio::sync::Notify::new());
    let mut coordinator = StartupCoordinator::default();
    coordinator.phase("product", "hangs", StartupPhaseFailurePolicy::Required, {
        let hang_opened = Arc::clone(&hang_opened);
        let cancel_now = Arc::clone(&cancel_now);
        move || {
            let guard = PanicOnDrop;
            let hang_opened = Arc::clone(&hang_opened);
            let cancel_now = Arc::clone(&cancel_now);
            async move {
                // Owned by the future: the guard only panics when the cancellation
                // drops the hung future inside the phase task.
                let _alive = guard;
                hang_opened.notify_one();
                cancel_now.notified().await;
                std::future::pending::<Result<(), crate::PhaseError>>().await
            }
        }
    });

    let shutdown = tokio_util::sync::CancellationToken::new();
    tokio::spawn({
        let hang_opened = Arc::clone(&hang_opened);
        let cancel_now = Arc::clone(&cancel_now);
        let shutdown = shutdown.clone();
        async move {
            hang_opened.notified().await;
            shutdown.cancel();
            cancel_now.notify_waiters();
        }
    });

    let report = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        coordinator.run(&shutdown),
    )
    .await
    .expect("the coordinator should survive the destructor panic and finish");
    assert!(report.was_cancelled());
    assert!(
        !report.phases.iter().any(|phase| phase.name == "hangs"),
        "the hung phase never completed and never entered the report"
    );
}
