use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::time::Duration;

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::super::tests::config;
use super::DerivedConfig;
use crate::{SyncConfigSnapshot, SyncRuntimeConfig, read_bool};

/// The stored `origins`.
fn origins(values: &SyncConfigSnapshot) -> Option<String> {
    values.get("origins").map(str::to_owned)
}

/// Each kind of change is seen by the next read; a read without one builds nothing.
#[test]
fn every_change_rebuilds_once_and_nothing_else_does() {
    // Build functions are plain functions: each test counts in its own static.
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    fn counted(values: &SyncConfigSnapshot) -> Option<String> {
        BUILDS.fetch_add(1, Ordering::SeqCst);
        origins(values)
    }

    let values = Arc::new(SyncRuntimeConfig::new());
    let derived = DerivedConfig::new(values.clone(), counted);
    assert_eq!(BUILDS.load(Ordering::SeqCst), 0, "nothing before a read");
    let expect = |value: Option<&str>, built: usize, step: &str| {
        for _ in 0..3 {
            assert_eq!(derived.get().as_deref(), value, "{step}");
        }
        assert_eq!(BUILDS.load(Ordering::SeqCst), built, "{step}");
    };
    expect(None, 1, "empty");
    values.apply(config("origins", "a", false));
    expect(Some("a"), 2, "apply");
    values.replace(vec![config("origins", "b", false)]);
    expect(Some("b"), 3, "replace");
    values.remove("origins");
    expect(None, 4, "remove");

    values.remove("origins");
    values.replace(Vec::new());
    expect(None, 4, "no change");
    values.apply(config("origins", "c", false));
    expect(Some("c"), 5, "a new key");
    let mut touched = config("origins", "c", false);
    touched.updated_at += chrono::TimeDelta::seconds(1);
    values.apply(touched.clone());
    values.replace(vec![touched]);
    expect(Some("c"), 5, "bookkeeping only");
    values.apply(config("origins", "d", true));
    values.replace(vec![config("origins", "e", true)]);
    expect(Some("c"), 5, "a change held until a restart");
}

/// A change that lands while the value is being built: the build's result belongs to the old
/// revision, so it is never served as the new one.
#[test]
fn a_change_during_the_build_is_built_again() {
    /// Only the first build stops.
    static PAUSE: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> = Mutex::new(None);
    fn paused(values: &SyncConfigSnapshot) -> Option<String> {
        let first = PAUSE.lock().expect("pause").take();
        if let Some((started, resume)) = first {
            started.send(()).expect("the test waits");
            resume.recv().expect("the test resumes");
        }
        origins(values)
    }

    let values = Arc::new(SyncRuntimeConfig::new());
    values.apply(config("origins", "old", false));
    let (started_tx, started) = mpsc::channel();
    let (resume, resume_rx) = mpsc::channel::<()>();
    *PAUSE.lock().expect("pause") = Some((started_tx, resume_rx));
    let derived = DerivedConfig::new(values.clone(), paused);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| derived.get());
        started.recv().expect("the first build runs");
        // The build holds no lock of the configuration: this would deadlock otherwise.
        values.apply(config("origins", "new", false));
        assert_eq!(values.get("origins").as_deref(), Some("new"));
        resume.send(()).expect("the build waits");
        assert_eq!(
            first.join().expect("first read").as_deref(),
            Some("old"),
            "that read began before the change"
        );
    });
    assert_eq!(derived.get().as_deref(), Some("new"));
}

/// Readers that meet a change together share one build. The build's own WARN is not deduplicated
/// by anything else, and the build ends only after every reader has started its `get`.
#[test]
fn readers_that_meet_a_change_share_one_build() {
    const READERS: usize = 8;
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    static READING: AtomicUsize = AtomicUsize::new(0);
    fn slow(values: &SyncConfigSnapshot) -> Option<String> {
        BUILDS.fetch_add(1, Ordering::SeqCst);
        aster_forge_logging::warn!("built");
        while READING.load(Ordering::SeqCst) < READERS {
            std::thread::yield_now();
        }
        // From just before its `get` to inside it, a reader needs a moment more.
        std::thread::sleep(Duration::from_millis(50));
        origins(values)
    }

    let values = Arc::new(SyncRuntimeConfig::new());
    let derived = DerivedConfig::new(values.clone(), slow);
    let logs = CapturedLogs::new();
    for (change, value) in ["a", "b", "c"].into_iter().enumerate() {
        values.apply(config("origins", value, false));
        READING.store(0, Ordering::SeqCst);
        std::thread::scope(|scope| {
            for _ in 0..READERS {
                scope.spawn(|| {
                    logs.capture(|| {
                        READING.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(derived.get().as_deref(), Some(value));
                    });
                });
            }
        });
        assert_eq!(BUILDS.load(Ordering::SeqCst), change + 1, "{value}");
        let warned = logs
            .events()
            .iter()
            .filter(|event| event.level == Level::Warn)
            .count();
        assert_eq!(warned, change + 1, "{value}: {}", logs.text());
    }
}

/// An invalid value under load warns once per change of it, also when an unrelated change builds
/// the value again, and the warning never holds the value.
#[test]
fn an_invalid_value_warns_once_per_change_under_load() {
    const READERS: usize = 8;
    fn cors_enabled(values: &SyncConfigSnapshot) -> bool {
        read_bool(values, "cors_enabled", false)
    }

    let values = Arc::new(SyncRuntimeConfig::new());
    let derived = DerivedConfig::new(values.clone(), cors_enabled);
    let logs = CapturedLogs::new();
    let mut warnings = 0;
    for (key, value, warns) in [
        ("cors_enabled", "secret-one", true),
        ("unrelated", "x", false),
        ("cors_enabled", "secret-two", true),
    ] {
        values.apply(config(key, value, false));
        let barrier = Barrier::new(READERS);
        std::thread::scope(|scope| {
            for _ in 0..READERS {
                scope.spawn(|| {
                    logs.capture(|| {
                        barrier.wait();
                        for _ in 0..100 {
                            assert!(!*derived.get());
                        }
                    });
                });
            }
        });
        warnings += usize::from(warns);
        let warned = logs
            .events()
            .iter()
            .filter(|event| event.level == Level::Warn)
            .count();
        assert_eq!(warned, warnings, "after {key}: {}", logs.text());
    }
    assert!(!logs.text().contains("secret"), "{}", logs.text());
}

/// A build that panics leaves nothing behind: the next read builds.
#[test]
fn a_panicking_build_is_tried_again() {
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    fn panics_first(_: &SyncConfigSnapshot) -> i32 {
        assert!(BUILDS.fetch_add(1, Ordering::SeqCst) > 0, "the first build");
        7
    }

    let derived = DerivedConfig::new(Arc::new(SyncRuntimeConfig::new()), panics_first);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| derived.get()))
        .expect_err("the build panicked");
    assert_eq!(*derived.get(), 7);
}
