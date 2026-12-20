//! Real termination-signal integration tests (#912): a child process runs `AsterRuntime` and the
//! parent sends it SIGTERM or SIGINT. The unit tests drive the same cancellation path through the
//! builder's shutdown token; these tests cover the real listener install, handler, token and
//! startup checkpoint chain end to end, in an isolated child so the test binary's own signal
//! disposition is never touched.
#![cfg(unix)]
#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aster_forge_runtime::*;
use aster_forge_test::temp::TestTempDir;
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const CHILD_DIR: &str = "ASTER_FORGE_RUNTIME_SIGNAL_CHILD_DIR";
const CHILD_MODE: &str = "ASTER_FORGE_RUNTIME_SIGNAL_CHILD_MODE";
const READY_FILE: &str = "ready";
const RESULT_FILE: &str = "result.json";

fn push(events: &Arc<Mutex<Vec<String>>>, event: &str) {
    events.lock().unwrap().push(event.to_string());
}

fn startup_summary(report: &StartupReport) -> Vec<String> {
    report
        .phases
        .iter()
        .map(|phase| {
            let status = match &phase.status {
                StartupPhaseStatus::Succeeded => "succeeded",
                StartupPhaseStatus::Failed(_) => "failed",
                StartupPhaseStatus::SkippedAfterFailure(_) => "skipped",
            };
            format!("{}:{status}", phase.name)
        })
        .collect()
}

fn shutdown_summary(report: &ShutdownReport) -> Vec<String> {
    report
        .phases
        .iter()
        .map(|phase| {
            let status = match &phase.status {
                ShutdownPhaseStatus::Succeeded => "succeeded",
                ShutdownPhaseStatus::Failed(_) => "failed",
                ShutdownPhaseStatus::TimedOut => "timed_out",
            };
            format!("{}:{status}", phase.name)
        })
        .collect()
}

/// Runs in a child process: `run_child` starts this exact test with the environment set.
/// Without it (the normal test run) it returns at once.
#[tokio::test]
async fn child_fixture() {
    let Ok(dir) = std::env::var(CHILD_DIR) else {
        return;
    };
    let dir = PathBuf::from(dir);
    let mode = std::env::var(CHILD_MODE).expect("child mode");
    let result = match mode.as_str() {
        "hung-startup" => child_hung_startup(&dir).await,
        "service" => child_service(&dir).await,
        other => panic!("unknown child mode {other}"),
    };
    std::fs::write(dir.join(RESULT_FILE), serde_json::to_vec(&result).unwrap()).unwrap();
}

/// A first startup phase that completes and registers cleanup, a second phase that signals
/// readiness and hangs forever, and a product stop hook that must not run.
async fn child_hung_startup(dir: &Path) -> Value {
    let events = Arc::new(Mutex::new(Vec::new()));
    let ready = dir.join(READY_FILE);
    let stop_events = Arc::clone(&events);
    let first_started = Arc::clone(&events);
    let first_closed = Arc::clone(&events);
    let second_started = Arc::clone(&events);
    let outcome = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            std::future::pending::<()>(),
            CancellationToken::default(),
            move || {
                let events = Arc::clone(&stop_events);
                async move { push(&events, "stop_hook") }
            },
        ))
        .component(move |registry: &mut RuntimeComponentRegistry| {
            registry
                .component("first")
                .kind(RuntimeComponentKind::Core)
                .startup(
                    "first_connect",
                    StartupPhaseFailurePolicy::Required,
                    move || {
                        let events = Arc::clone(&first_started);
                        async move {
                            push(&events, "first_started");
                            Ok(())
                        }
                    },
                )
                .shutdown("first_close", None, move || {
                    let events = Arc::clone(&first_closed);
                    async move {
                        push(&events, "first_shutdown");
                        Ok(())
                    }
                });
            registry
                .component("second")
                .kind(RuntimeComponentKind::Core)
                .startup(
                    "second_connect",
                    StartupPhaseFailurePolicy::Required,
                    move || {
                        let events = Arc::clone(&second_started);
                        let ready = ready.clone();
                        async move {
                            push(&events, "second_started");
                            std::fs::write(&ready, b"ready").unwrap();
                            std::future::pending::<Result<(), PhaseError>>().await
                        }
                    },
                );
        })
        .run()
        .await;
    let AsterRuntimeError::StartupCancelled {
        startup_report,
        shutdown_report,
    } = outcome.expect_err("the signal must cancel the hung startup")
    else {
        panic!("expected StartupCancelled");
    };
    assert!(startup_report.was_cancelled());
    json!({
        "outcome": "cancelled",
        "startup": startup_summary(&startup_report),
        "shutdown": shutdown_summary(&shutdown_report),
        "events": events.lock().unwrap().clone(),
    })
}

/// Startup completes, the service waits, and the product stop hook ends it: a signal after
/// takeover must reach the hook through the real signal listener.
async fn child_service(dir: &Path) -> Value {
    let events = Arc::new(Mutex::new(Vec::new()));
    let ready = dir.join(READY_FILE);
    let stop = Arc::new(Notify::new());
    let stop_events = Arc::clone(&events);
    let stop_notify = Arc::clone(&stop);
    let first_started = Arc::clone(&events);
    let first_closed = Arc::clone(&events);
    let outcome = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            async move {
                std::fs::write(&ready, b"ready").unwrap();
                stop.notified().await;
                Ok::<u8, &'static str>(42)
            },
            CancellationToken::default(),
            move || {
                let events = Arc::clone(&stop_events);
                let stop = Arc::clone(&stop_notify);
                async move {
                    push(&events, "stop_hook");
                    stop.notify_one();
                }
            },
        ))
        .component(move |registry: &mut RuntimeComponentRegistry| {
            registry
                .component("first")
                .kind(RuntimeComponentKind::Core)
                .startup(
                    "first_connect",
                    StartupPhaseFailurePolicy::Required,
                    move || {
                        let events = Arc::clone(&first_started);
                        async move {
                            push(&events, "first_started");
                            Ok(())
                        }
                    },
                )
                .shutdown("first_close", None, move || {
                    let events = Arc::clone(&first_closed);
                    async move {
                        push(&events, "first_shutdown");
                        Ok(())
                    }
                });
        })
        .run()
        .await
        .expect("the service ends through its stop hook");
    json!({
        "outcome": "ok",
        "value": outcome.unwrap(),
        "events": events.lock().unwrap().clone(),
    })
}

fn wait_for_file(child: &mut Child, path: &Path, timeout: Duration) {
    let started = Instant::now();
    while !path.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("child exited before signalling readiness: {status}");
        }
        assert!(
            started.elapsed() < timeout,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if started.elapsed() >= timeout {
            child.kill().unwrap();
            let status = child.wait().unwrap();
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            panic!(
                "child did not exit within {timeout:?} after the signal (killed: {status})\n{stderr}"
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Spawns the child fixture, waits until its startup is hung (or its service is running), sends
/// `signal`, and returns the child's recorded result.
fn run_child(mode: &str, signal: Signal) -> Value {
    let dir = TestTempDir::new("runtime-signal");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_fixture",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_DIR, dir.path())
        .env(CHILD_MODE, mode)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_file(&mut child, &dir.join(READY_FILE), Duration::from_secs(10));
    let pid = Pid::from_child(&child);
    kill_process(pid, signal).unwrap();
    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_string(&mut stderr).unwrap();
    }
    assert!(status.success(), "child exited with {status}\n{stderr}");
    let text = std::fs::read_to_string(dir.join(RESULT_FILE)).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn assert_hung_startup_cancelled(result: &Value) {
    assert_eq!(result["outcome"], "cancelled", "{result}");
    assert_eq!(
        result["startup"],
        json!(["first_connect:succeeded"]),
        "the completed phase stays in the startup report; the hung phase is absent: {result}"
    );
    assert_eq!(
        result["shutdown"],
        json!(["first_close:succeeded"]),
        "the completed component is cleaned up: {result}"
    );
    assert_eq!(
        result["events"],
        json!(["first_started", "second_started", "first_shutdown"]),
        "the product stop hook and the hung phase never ran: {result}"
    );
}

#[test]
fn sigterm_interrupts_a_hung_startup_and_cleans_completed_phases() {
    let result = run_child("hung-startup", Signal::TERM);
    assert_hung_startup_cancelled(&result);
}

#[test]
fn sigint_interrupts_a_hung_startup_and_cleans_completed_phases() {
    let result = run_child("hung-startup", Signal::INT);
    assert_hung_startup_cancelled(&result);
}

#[test]
fn sigterm_after_takeover_runs_the_product_stop_hook() {
    let result = run_child("service", Signal::TERM);
    assert_eq!(result["outcome"], "ok", "{result}");
    assert_eq!(result["value"], 42, "{result}");
    assert_eq!(
        result["events"],
        json!(["first_started", "stop_hook", "first_shutdown"]),
        "{result}"
    );
}
