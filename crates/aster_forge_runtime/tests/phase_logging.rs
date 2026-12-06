//! What startup and shutdown phases log (#294): every phase runs inside its own span, which
//! frames the phase's events and Forge's lines about it; a required phase's failure is returned,
//! and only the coordinator that folds it into a report logs it at ERROR.

use std::time::Duration;

use aster_forge_logging::Level;
use aster_forge_logging::test_support::{CapturedEvent, CapturedLogs};
use aster_forge_runtime::{
    RuntimeComponentRegistry, ShutdownCoordinator, StartupCoordinator, run_optional_startup_phase,
    run_required_startup_phase,
};

fn span_fields(event: &CapturedEvent, name: &str) -> Vec<(&'static str, String)> {
    let spans = event
        .spans
        .iter()
        .filter(|span| span.name == name)
        .collect::<Vec<_>>();
    assert_eq!(spans.len(), 1, "one {name} span frames {event:?}");
    spans[0].fields.clone()
}

fn fields(pairs: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    pairs
        .iter()
        .map(|(name, value)| (*name, (*value).to_owned()))
        .collect()
}

fn find<'a>(events: &'a [CapturedEvent], message: &str) -> &'a CapturedEvent {
    events
        .iter()
        .find(|event| event.message == message)
        .unwrap_or_else(|| panic!("no event {message:?} in {events:#?}"))
}

#[tokio::test]
async fn startup_phase_spans_frame_the_phase_and_its_lines() {
    let logs = CapturedLogs::new();
    let mut coordinator = StartupCoordinator::new();
    coordinator
        .required("database", || async {
            aster_forge_logging::debug!("product connected");
            Ok(())
        })
        .optional("metrics", || async { Err("exporter unavailable".into()) });
    let report = logs.capture_future(coordinator.run()).await;
    assert!(!report.aborted());

    let events = logs.events();
    let starting = events
        .iter()
        .filter(|event| event.message == "starting startup phase")
        .collect::<Vec<_>>();
    assert_eq!(starting.len(), 2, "{}", logs.text());
    assert!(starting.iter().all(|event| event.level == Level::Debug));

    let database = fields(&[("phase", "database"), ("policy", "required")]);
    for message in [
        "starting startup phase",
        "product connected",
        "startup phase completed",
    ] {
        assert_eq!(
            span_fields(find(&events, message), "startup_phase"),
            database
        );
    }
    let completed = find(&events, "startup phase completed");
    assert_eq!(completed.level, Level::Info);
    assert!(completed.field("elapsed_ms").is_some(), "{completed:?}");
    assert_eq!(completed.field("phase"), None, "the span carries the phase");

    let skipped = find(&events, "optional startup phase failed; continuing startup");
    assert_eq!(skipped.level, Level::Warn);
    assert_eq!(
        span_fields(skipped, "startup_phase"),
        fields(&[("phase", "metrics"), ("policy", "optional")])
    );
}

#[tokio::test]
async fn a_required_phase_failure_is_returned_and_logged_at_error_only_by_the_coordinator() {
    let logs = CapturedLogs::new();
    let returned = logs
        .capture_future(run_required_startup_phase("state", || async {
            Err::<(), _>(std::io::Error::other("database unavailable"))
        }))
        .await;
    assert!(returned.is_err());
    let events = logs.events();
    assert!(
        events
            .iter()
            .all(|event| matches!(event.level, Level::Debug | Level::Trace)),
        "the caller reports a returned failure: {}",
        logs.text()
    );
    let failed = find(
        &events,
        "required startup phase failed; returning the error",
    );
    assert_eq!(
        span_fields(failed, "startup_phase"),
        fields(&[("phase", "state"), ("policy", "required")])
    );

    let logs = CapturedLogs::new();
    let mut coordinator = StartupCoordinator::new();
    coordinator.required("database", || async { Err("database unavailable".into()) });
    let report = logs.capture_future(coordinator.run()).await;
    assert!(report.aborted());
    let errors = logs
        .events()
        .into_iter()
        .filter(|event| event.level == Level::Error)
        .collect::<Vec<_>>();
    assert_eq!(errors.len(), 1, "{}", logs.text());
    assert_eq!(errors[0].message, "startup phase failed");
}

#[tokio::test]
async fn an_optional_phase_runs_in_its_span() {
    let logs = CapturedLogs::new();
    let report = logs
        .capture_future(run_optional_startup_phase("warmup", || async {
            aster_forge_logging::trace!("product warmed up");
            Ok::<(), std::io::Error>(())
        }))
        .await;
    assert!(report.status.is_success());
    assert_eq!(
        span_fields(find(&logs.events(), "product warmed up"), "startup_phase"),
        fields(&[("phase", "warmup"), ("policy", "optional")])
    );
}

#[tokio::test]
async fn shutdown_phase_spans_carry_the_phase_and_its_timeout() {
    let logs = CapturedLogs::new();
    let mut coordinator = ShutdownCoordinator::new();
    coordinator
        .phase("tasks", Some(Duration::from_secs(5)), || async {
            aster_forge_logging::debug!("product tasks stopped");
            Ok(())
        })
        .phase("audit", None, || async { Err("flush failed".into()) });
    let report = logs.capture_future(coordinator.run()).await;
    assert!(report.has_failures());

    let events = logs.events();
    let tasks = fields(&[("phase", "tasks"), ("timeout_ms", "5000")]);
    for message in [
        "starting shutdown phase",
        "product tasks stopped",
        "shutdown phase completed",
    ] {
        assert_eq!(span_fields(find(&events, message), "shutdown_phase"), tasks);
    }
    assert_eq!(find(&events, "starting shutdown phase").level, Level::Debug);
    let completed = find(&events, "shutdown phase completed");
    assert_eq!(completed.level, Level::Info);
    assert!(completed.field("elapsed_ms").is_some(), "{completed:?}");
    let failed = find(&events, "shutdown phase failed");
    assert_eq!(failed.level, Level::Error);
    assert_eq!(
        span_fields(failed, "shutdown_phase"),
        fields(&[("phase", "audit")]),
        "a phase without a timeout has no timeout_ms"
    );
}

#[tokio::test]
async fn component_shutdown_phases_run_in_their_spans() {
    let logs = CapturedLogs::new();
    let mut registry = RuntimeComponentRegistry::new();
    registry.component("database").shutdown(
        "database_close",
        Some(Duration::from_millis(1500)),
        || async {
            aster_forge_logging::debug!("product pool closed");
            Ok(())
        },
    );
    let report = logs.capture_future(registry.shutdown()).await;
    assert!(!report.has_failures());
    assert_eq!(
        span_fields(
            find(&logs.events(), "product pool closed"),
            "shutdown_phase"
        ),
        fields(&[("phase", "database_close"), ("timeout_ms", "1500")])
    );
}
