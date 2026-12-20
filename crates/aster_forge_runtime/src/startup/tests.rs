#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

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
        .phase("database", StartupPhaseFailurePolicy::Required, || async {
            Ok(())
        })
        .phase("cache", StartupPhaseFailurePolicy::Required, || async {
            Ok(())
        });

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
        .phase("database", StartupPhaseFailurePolicy::Required, || async {
            connect_test_database()?;
            Ok(())
        })
        .phase("cache", StartupPhaseFailurePolicy::Required, || async {
            Ok(())
        });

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
        .phase("metrics", StartupPhaseFailurePolicy::Optional, || async {
            Err("prometheus unavailable".into())
        })
        .phase("database", StartupPhaseFailurePolicy::Required, || async {
            Ok(())
        });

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
    coordinator.phase("database", StartupPhaseFailurePolicy::Required, || async {
        panic!("startup hook failed")
    });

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
async fn cancellation_isolates_a_phase_destructor_panic() {
    // The phase future owns a guard that panics when dropped: when the cancellation
    // drops the hung future, the destructor panic must stay isolated in the phase task
    // instead of unwinding through the coordinator and skipping component cleanup.
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("destructor panic while the cancellation drops the phase");
        }
    }

    let mut coordinator = StartupCoordinator::default();
    coordinator.phase("hangs", StartupPhaseFailurePolicy::Required, || {
        let guard = PanicOnDrop;
        async move {
            let _alive = guard;
            std::future::pending::<Result<(), crate::PhaseError>>().await
        }
    });

    let shutdown = tokio_util::sync::CancellationToken::new();
    let runner = tokio::spawn(coordinator.run(&shutdown));
    tokio::task::yield_now().await;
    shutdown.cancel();

    let report = tokio::time::timeout(std::time::Duration::from_secs(1), runner)
        .await
        .expect("the coordinator should survive the destructor panic and finish")
        .expect("the coordinator task should not panic");
    assert!(report.was_cancelled());
    assert!(
        !report.phases.iter().any(|phase| phase.name == "hangs"),
        "the hung phase never completed and never entered the report"
    );
}
