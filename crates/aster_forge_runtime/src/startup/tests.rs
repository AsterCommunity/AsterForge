use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    RuntimeTempDirError, RuntimeTempScopeProblem, StartupCoordinator, StartupPhaseFailurePolicy,
    StartupPhaseStatus, create_runtime_temp_dir_guard, ensure_runtime_temp_dir,
    run_optional_startup_phase, run_required_startup_phase,
};
use crate::{PhaseError, PhasePanicked};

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
    let mut coordinator = StartupCoordinator::new();
    coordinator
        .required("database", || async { Ok(()) })
        .required("cache", || async { Ok(()) });

    let report = coordinator.run().await;

    assert_eq!(coordinator.len(), 2);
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
    let mut coordinator = StartupCoordinator::new();
    coordinator
        .required("database", || async {
            connect_test_database()?;
            Ok(())
        })
        .required("cache", || async { Ok(()) });

    let report = coordinator.run().await;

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
    let mut coordinator = StartupCoordinator::new();
    coordinator
        .optional("metrics", || async { Err("prometheus unavailable".into()) })
        .required("database", || async { Ok(()) });

    let report = coordinator.run().await;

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
    let mut coordinator = StartupCoordinator::new();
    coordinator.required("database", || async { panic!("startup hook failed") });

    let report = coordinator.run().await;

    assert!(report.aborted());
    assert!(
        report.phases[0]
            .status
            .error()
            .is_some_and(<dyn std::error::Error + Send + Sync>::is::<PhasePanicked>)
    );
}

#[tokio::test]
async fn run_required_startup_phase_returns_product_value() {
    let outcome =
        run_required_startup_phase("build_state", || async { Ok::<_, std::io::Error>("state") })
            .await
            .expect("phase should succeed");

    assert_eq!(outcome.value, "state");
    assert_eq!(outcome.report.name, "build_state");
    assert!(outcome.report.status.is_success());
    assert_eq!(
        outcome.report.failure_policy,
        StartupPhaseFailurePolicy::Required
    );
}

#[tokio::test]
async fn run_required_startup_phase_preserves_product_error() {
    let error = run_required_startup_phase("build_state", || async {
        Err::<(), _>(std::io::Error::other("database unavailable"))
    })
    .await
    .expect_err("phase should return product error");

    let error = error
        .downcast::<std::io::Error>()
        .expect("the product's own error type");
    assert_eq!(error.to_string(), "database unavailable");
}

#[tokio::test]
async fn run_required_startup_phase_accepts_a_phase_error() {
    let error = run_required_startup_phase("build_state", || async {
        Err::<(), PhaseError>(PhasePanicked.into())
    })
    .await
    .expect_err("phase should return its error");

    assert!(error.is::<PhasePanicked>());
}

#[tokio::test]
async fn run_optional_startup_phase_reports_failure_without_returning_error() {
    let report = run_optional_startup_phase("metrics", || async {
        Err::<(), _>("prometheus unavailable")
    })
    .await;

    assert_eq!(report.name, "metrics");
    assert_eq!(report.failure_policy, StartupPhaseFailurePolicy::Optional);
    assert!(matches!(
        &report.status,
        StartupPhaseStatus::SkippedAfterFailure(error)
            if error.to_string() == "prometheus unavailable"
    ));
}
