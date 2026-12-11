#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Barrier, Mutex, mpsc};
use std::time::Duration;

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_utils::setting::{Bounded, Positive, Switch};

use super::super::tests::config;
use super::DerivedConfig;
use crate::system::{ConfigKey, ConfigReadError, SyncConfigSnapshot, SyncRuntimeConfig};

/// The registry marker of these tests' keys and cache.
struct Test;

const CORS_ENABLED: ConfigKey<Switch, Test> =
    ConfigKey::new("cors_enabled", || Switch::from(false));
const SIGNUP_OPEN: ConfigKey<Switch, Test> = ConfigKey::new("signup_open", || Switch::from(false));

/// The stored `origins`.
#[expect(
    clippy::unnecessary_wraps,
    reason = "a DerivedConfig build function, which can refuse"
)]
fn origins(values: &SyncConfigSnapshot<Test>) -> Result<Option<String>, ConfigReadError> {
    Ok(values.get("origins").map(str::to_owned))
}

/// `cors_enabled`, an on/off setting: refused when it is not one.
fn cors_enabled(values: &SyncConfigSnapshot<Test>) -> Result<bool, ConfigReadError> {
    Ok(CORS_ENABLED.read(values)?.get())
}

/// The events of `logs` at `level`.
fn at(logs: &CapturedLogs, level: Level) -> Vec<String> {
    logs.events()
        .into_iter()
        .filter(|event| event.level == level)
        .map(|event| event.message)
        .collect()
}

/// Built at creation; each kind of change is seen by the next read; a read without one builds
/// nothing.
#[test]
fn every_change_rebuilds_once_and_nothing_else_does() {
    // Build functions are plain functions: each test counts in its own static.
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    fn counted(values: &SyncConfigSnapshot<Test>) -> Result<Option<String>, ConfigReadError> {
        BUILDS.fetch_add(1, Ordering::SeqCst);
        origins(values)
    }

    let loaded = SyncRuntimeConfig::<Test>::load_at_startup(Vec::new());
    let derived = DerivedConfig::new(&loaded, counted).unwrap();
    let values = loaded.into_config();
    assert_eq!(BUILDS.load(Ordering::SeqCst), 1, "built at creation");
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
    /// Only the build after it is armed stops.
    static PAUSE: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> = Mutex::new(None);
    fn paused(values: &SyncConfigSnapshot<Test>) -> Result<Option<String>, ConfigReadError> {
        let armed = PAUSE.lock().expect("pause").take();
        if let Some((started, resume)) = armed {
            started.send(()).expect("the test waits");
            resume.recv().expect("the test resumes");
        }
        origins(values)
    }

    let loaded = SyncRuntimeConfig::<Test>::load_at_startup(Vec::new());
    let derived = DerivedConfig::new(&loaded, paused).unwrap();
    let values = loaded.into_config();
    values.apply(config("origins", "old", false));
    let (started_tx, started) = mpsc::channel();
    let (resume, resume_rx) = mpsc::channel::<()>();
    *PAUSE.lock().expect("pause") = Some((started_tx, resume_rx));
    std::thread::scope(|scope| {
        let first = scope.spawn(|| derived.get());
        started.recv().expect("the first build runs");
        // The build holds no lock of the configuration: this would deadlock otherwise.
        values.apply(config("origins", "new", false));
        assert_eq!(values.snapshot().get("origins"), Some("new"));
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
    static READING: AtomicUsize = AtomicUsize::new(READERS);
    fn slow(values: &SyncConfigSnapshot<Test>) -> Result<Option<String>, ConfigReadError> {
        BUILDS.fetch_add(1, Ordering::SeqCst);
        aster_forge_logging::warn!("built");
        while READING.load(Ordering::SeqCst) < READERS {
            std::thread::yield_now();
        }
        // From just before its `get` to inside it, a reader needs a moment more.
        std::thread::sleep(Duration::from_millis(50));
        origins(values)
    }

    let loaded = SyncRuntimeConfig::<Test>::load_at_startup(Vec::new());
    // `READING` starts full, so the build at creation does not wait for readers.
    let derived = DerivedConfig::new(&loaded, slow).unwrap();
    let values = loaded.into_config();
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
        assert_eq!(BUILDS.load(Ordering::SeqCst), change + 2, "{value}");
        assert_eq!(at(&logs, Level::Warn).len(), change + 1, "{}", logs.text());
    }
}

/// A loaded value that does not parse refuses startup, naming the key and never the value, and
/// logs nothing; a valid one is the first value.
#[test]
fn an_invalid_loaded_value_refuses_startup() {
    let loaded = SyncRuntimeConfig::<Test>::load_at_startup(vec![config(
        "cors_enabled",
        "secret-text",
        false,
    )]);
    let logs = CapturedLogs::new();
    let Err(refused) = logs.capture(|| DerivedConfig::new(&loaded, cors_enabled)) else {
        panic!("startup is refused");
    };
    assert_eq!(refused.key(), "cors_enabled");
    assert!(
        !format!("{refused}{refused:?}").contains("secret"),
        "{refused:?}"
    );
    assert_eq!(logs.text(), "", "a returned refusal is not logged");

    let loaded =
        SyncRuntimeConfig::<Test>::load_at_startup(vec![config("cors_enabled", "on", false)]);
    let derived = DerivedConfig::new(&loaded, cors_enabled).unwrap();
    assert!(*derived.get());
}

/// While a value is refused, a valid change of another key the same build reads is held back
/// with the last good value: one INFO per such change names the refused key.
#[test]
fn a_change_held_back_by_a_refused_value_is_reported() {
    fn both(values: &SyncConfigSnapshot<Test>) -> Result<(bool, bool), ConfigReadError> {
        Ok((cors_enabled(values)?, SIGNUP_OPEN.read(values)?.get()))
    }

    let loaded = SyncRuntimeConfig::<Test>::load_at_startup(Vec::new());
    let derived = DerivedConfig::new(&loaded, both).unwrap();
    let values = loaded.into_config();
    let logs = CapturedLogs::new();
    logs.capture(|| {
        values.apply(config("cors_enabled", "secret-text", false));
        assert_eq!(*derived.get(), (false, false));
        values.apply(config("signup_open", "on", false));
        assert_eq!(*derived.get(), (false, false), "held back");
        values.apply(config("signup_open", "off", false));
        assert_eq!(*derived.get(), (false, false));
        values.apply(config("cors_enabled", "on", false));
        assert_eq!(*derived.get(), (true, false));
    });
    assert_eq!(at(&logs, Level::Warn).len(), 1, "{}", logs.text());
    let held: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| {
            event.message
                == "runtime config changed while a refused value keeps the last good one in use"
        })
        .map(|event| (event.level, event.field("key").map(str::to_owned)))
        .collect();
    assert_eq!(
        held,
        vec![(Level::Info, Some("cors_enabled".to_owned())); 2],
        "{}",
        logs.text()
    );
    assert!(!logs.text().contains("secret"), "{}", logs.text());
}

/// While running, a refused value keeps the last good value: one WARN per refused stored value,
/// also when an unrelated change builds again or many readers meet it, the chain at DEBUG, one
/// INFO when it builds again, and never the value.
#[test]
fn a_refused_value_keeps_the_last_good_one_and_warns_once_per_value() {
    const READERS: usize = 8;
    let loaded =
        SyncRuntimeConfig::<Test>::load_at_startup(vec![config("cors_enabled", "yes", false)]);
    let derived = DerivedConfig::new(&loaded, cors_enabled).unwrap();
    let values = loaded.into_config();
    let logs = CapturedLogs::new();
    let mut warnings = 0;
    for (key, value, enabled, warns) in [
        ("cors_enabled", "secret-one", true, true),
        ("unrelated", "x", true, false),
        ("cors_enabled", "secret-two", true, true),
        ("cors_enabled", "off", false, false),
        ("cors_enabled", "secret-three", false, true),
    ] {
        values.apply(config(key, value, false));
        let barrier = Barrier::new(READERS);
        std::thread::scope(|scope| {
            for _ in 0..READERS {
                scope.spawn(|| {
                    logs.capture(|| {
                        barrier.wait();
                        for _ in 0..100 {
                            assert_eq!(*derived.get(), enabled, "after {key}");
                        }
                    });
                });
            }
        });
        warnings += usize::from(warns);
        assert_eq!(
            at(&logs, Level::Warn).len(),
            warnings,
            "after {key}: {}",
            logs.text()
        );
    }
    let warning = logs
        .events()
        .into_iter()
        .find(|event| event.level == Level::Warn)
        .expect("a warning");
    assert_eq!(warning.field("key"), Some("cors_enabled"));
    // The unrelated change was held back once, and the fix was accepted once.
    assert_eq!(
        at(&logs, Level::Info),
        [
            "runtime config changed while a refused value keeps the last good one in use",
            "runtime config accepted again"
        ],
        "{}",
        logs.text()
    );
    assert!(
        at(&logs, Level::Debug)
            .iter()
            .any(|message| message == "runtime config refused"),
        "{}",
        logs.text()
    );
    assert!(!logs.text().contains("secret"), "{}", logs.text());
}

/// A build that panics leaves nothing behind: the next read builds.
#[test]
fn a_panicking_build_is_tried_again() {
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    #[expect(
        clippy::unnecessary_wraps,
        reason = "a DerivedConfig build function, which can refuse"
    )]
    fn panics_once(_: &SyncConfigSnapshot<Test>) -> Result<Bounded<Positive>, ConfigReadError> {
        assert_ne!(
            BUILDS.fetch_add(1, Ordering::SeqCst),
            1,
            "the first rebuild"
        );
        Ok(Bounded::new::<7>())
    }

    let loaded = SyncRuntimeConfig::<Test>::load_at_startup(Vec::new());
    let derived = DerivedConfig::new(&loaded, panics_once).unwrap();
    let values = loaded.into_config();
    values.apply(config("any", "x", false));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| derived.get()))
        .expect_err("the build panicked");
    assert_eq!(derived.get().get::<u64>(), 7);
}
