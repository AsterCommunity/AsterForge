//! A capture sees every event of its scope, whichever thread registered the callsite first
//! (#375).
//!
//! `tracing-core` caches each callsite's interest. While at most one dispatcher is registered, a
//! callsite's first registration asks only the registering thread's default, holding no lock,
//! and stores the answer when it is done: a thread that captures nothing stores "never", and
//! when that store lands after the first capture's dispatcher rebuilt the cache, the capture
//! misses the callsite. No callsite carries a test hook (#490): the capture registers its peers
//! when it is built and re-asks every callsite before each capture call. Each test runs in a
//! fresh child process, where no dispatcher exists yet.
#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::future::Future as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tracing::subscriber::Interest;
use tracing::{Event, Metadata, Subscriber, span};

use super::super::CapturedLogs;

const CHILD: &str = "ASTER_FORGE_LOGGING_REGISTRATION_ORDER_CHILD";

/// Runs `body` in a fresh process running only the test `name` of this module.
fn in_child(name: &str, body: impl FnOnce()) {
    if std::env::var_os(CHILD).is_some() {
        body();
        return;
    }
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, module)| module);
    let test = format!("{module}::{name}");
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", &test, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .expect("child test runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child {test} failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn paused_probe() {
    crate::debug!(paused_probe = 1_u32, "probe");
}

/// How long the paused registration waits for the capture. Only the fixed order waits it out:
/// there the capture cannot be built while the registration is open.
const PAUSE: Duration = Duration::from_millis(250);

/// A thread default that captures nothing and holds `paused_probe`'s first registration open:
/// it reports entering it, then waits for the capture to be built (at most [`PAUSE`]) before
/// answering "never", as every thread that captures nothing answers.
struct PausedRegistration {
    pause: Mutex<Option<(Sender<()>, Receiver<()>)>>,
}

impl Subscriber for PausedRegistration {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if metadata.fields().field("paused_probe").is_some() {
            let pause = self
                .pause
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some((entered, built)) = pause {
                entered
                    .send(())
                    .expect("the test waits for the registration");
                // Built, or timed out because building waits for this registration.
                let _ = built.recv_timeout(PAUSE);
            }
        }
        Interest::never()
    }

    fn enabled(&self, _: &Metadata<'_>) -> bool {
        false
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, _: &Event<'_>) {}

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

/// The first capture of the process is built while another thread, which captures nothing, is
/// inside the callsite's first registration; the capture still sees the callsite afterwards.
#[test]
fn a_registration_open_while_the_first_capture_is_built_does_not_hide_the_callsite() {
    in_child(
        "a_registration_open_while_the_first_capture_is_built_does_not_hide_the_callsite",
        || {
            let (entered_sender, entered) = mpsc::channel();
            let (built, built_receiver) = mpsc::channel();
            let registering = std::thread::spawn(move || {
                let paused = tracing::Dispatch::new(PausedRegistration {
                    pause: Mutex::new(Some((entered_sender, built_receiver))),
                });
                tracing::dispatcher::with_default(&paused, paused_probe);
            });
            entered.recv().expect("the registration starts");
            let logs = CapturedLogs::new();
            // The registration may be gone already.
            let _ = built.send(());
            registering.join().expect("the registering thread");

            logs.capture(paused_probe);
            assert_eq!(logs.events().len(), 1, "{}", logs.text());
        },
    );
}

/// As [`a_registration_open_while_the_first_capture_is_built_does_not_hide_the_callsite`], with
/// the probe captured through [`CapturedLogs::capture_future`]: the future path re-asks the
/// callsites too.
#[test]
fn a_registration_open_while_the_first_capture_is_built_does_not_hide_the_callsite_from_a_future() {
    in_child(
        "a_registration_open_while_the_first_capture_is_built_does_not_hide_the_callsite_from_a_future",
        || {
            let (entered_sender, entered) = mpsc::channel();
            let (built, built_receiver) = mpsc::channel();
            let registering = std::thread::spawn(move || {
                let paused = tracing::Dispatch::new(PausedRegistration {
                    pause: Mutex::new(Some((entered_sender, built_receiver))),
                });
                tracing::dispatcher::with_default(&paused, paused_probe);
            });
            entered.recv().expect("the registration starts");
            let logs = CapturedLogs::new();
            // The registration may be gone already.
            let _ = built.send(());
            registering.join().expect("the registering thread");

            let mut future = std::pin::pin!(logs.capture_future(async { paused_probe() }));
            let ready = future
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
            assert!(ready.is_ready(), "the captured future never waits");
            assert_eq!(logs.events().len(), 1, "{}", logs.text());
        },
    );
}

/// A direct `tracing` callsite, not one of this crate's macros.
fn direct_probe() {
    tracing::event!(tracing::Level::INFO, "direct probe");
}

/// The process's first capture exists before any callsite of the macros: a direct `tracing`
/// callsite first hit on a thread that captures nothing is still captured afterwards, because
/// building the capture registered the peers too.
#[test]
fn a_direct_callsite_first_hit_after_the_first_capture_is_captured() {
    in_child(
        "a_direct_callsite_first_hit_after_the_first_capture_is_captured",
        || {
            let logs = CapturedLogs::new();
            std::thread::spawn(direct_probe)
                .join()
                .expect("the probing thread");
            logs.capture(direct_probe);
            assert_eq!(logs.events().len(), 1, "{}", logs.text());
        },
    );
}

/// Distinct callsites, each a fresh `tracing` callsite.
macro_rules! callsites {
    ($($site:literal)*) => {
        [$((|| crate::debug!(site = $site, "hammered")) as fn()),*]
    };
}

const CALLSITES: [fn(); 32] = callsites!(
    0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31
);

/// Threads that capture nothing hit the callsites from before the first capture exists until
/// after it ends, while another holds the probe's first registration open across the capture's
/// construction; every round of the capture sees every callsite. Each iteration is a fresh
/// process, so each builds the process's first capture.
///
/// A registration that began before the peers existed can still store its "never" after a
/// capture's rebuild (`register_peer_dispatchers`); the rounds wait for every hammering thread's
/// first pass, so every callsite's lock-free first registration has landed before they start.
#[test]
fn captures_see_callsites_hit_by_parallel_threads_that_capture_nothing() {
    const ITERATIONS: usize = 10;
    const ROUNDS: usize = 20;
    if std::env::var_os(CHILD).is_none() {
        for _ in 0..ITERATIONS {
            in_child(
                "captures_see_callsites_hit_by_parallel_threads_that_capture_nothing",
                || {},
            );
        }
        return;
    }

    let threads = std::thread::available_parallelism().map_or(4, |count| count.get().max(4));
    let stop = Arc::new(AtomicBool::new(false));
    // The probe is hit only once its first registration is open, so that one is held.
    let probe_registering = Arc::new(AtomicBool::new(false));
    let first_passes = Arc::new(AtomicUsize::new(0));
    let hammering: Vec<_> = (0..threads)
        .map(|offset| {
            let (stop, probe_registering, first_passes) = (
                Arc::clone(&stop),
                Arc::clone(&probe_registering),
                Arc::clone(&first_passes),
            );
            std::thread::spawn(move || {
                let mut first = true;
                while !stop.load(Ordering::Relaxed) {
                    for index in 0..CALLSITES.len() {
                        CALLSITES[(index + offset) % CALLSITES.len()]();
                    }
                    if probe_registering.load(Ordering::Relaxed) {
                        paused_probe();
                    }
                    if first {
                        first = false;
                        first_passes.fetch_add(1, Ordering::Release);
                    }
                }
            })
        })
        .collect();
    let (entered_sender, entered) = mpsc::channel();
    let (built, built_receiver) = mpsc::channel();
    let registering = std::thread::spawn(move || {
        let paused = tracing::Dispatch::new(PausedRegistration {
            pause: Mutex::new(Some((entered_sender, built_receiver))),
        });
        tracing::dispatcher::with_default(&paused, paused_probe);
    });
    entered.recv().expect("the registration starts");
    probe_registering.store(true, Ordering::Relaxed);
    let logs = CapturedLogs::new();
    // The registration may be gone already.
    let _ = built.send(());
    registering.join().expect("the registering thread");
    while first_passes.load(Ordering::Acquire) < threads {
        std::thread::yield_now();
    }

    for round in 0..ROUNDS {
        let before = logs.events().len();
        logs.capture(|| {
            for callsite in CALLSITES {
                callsite();
            }
            paused_probe();
        });
        assert_eq!(
            logs.events().len() - before,
            CALLSITES.len() + 1,
            "round {round}\n{}",
            logs.text()
        );
    }
    stop.store(true, Ordering::Relaxed);
    for thread in hammering {
        thread.join().expect("a hammering thread");
    }
}
