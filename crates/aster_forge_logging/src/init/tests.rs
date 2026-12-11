//! Initialization: every refusal of the section, `RUST_LOG`, a file or the `log` target happens
//! before anything global is installed, so those run in-process; successful and global-state
//! cases run in a child process each (where `has_been_set` is meaningful, as no scoped capture
//! ran), so the test binary keeps no global subscriber.
#![cfg_attr(
    feature = "fmt",
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
#![cfg_attr(
    any(feature = "fmt", feature = "log"),
    expect(
        clippy::disallowed_macros,
        reason = "the bridge tests emit through `log` as log-only crates (reqwest, rustls) do"
    )
)]

use std::ffi::OsString;

use super::Logging;
use crate::{LoggingConfig, LoggingConfigError, LoggingInitError, StartupNotes};
#[cfg(any(feature = "fmt", feature = "log"))]
use crate::{OutputConfig, RustLogError};

#[cfg(any(feature = "fmt", feature = "log"))]
const CHILD: &str = "ASTER_FORGE_LOGGING_INIT_CHILD";

/// Runs `body` in a fresh process running only the test `name` of this module, with `RUST_LOG`
/// set to `rust_log` or removed. Returns the child's stderr (empty in the child).
#[cfg(any(feature = "fmt", feature = "log"))]
fn in_child(name: &str, rust_log: Option<&str>, body: impl FnOnce()) -> String {
    if std::env::var_os(CHILD).is_some() {
        body();
        return String::new();
    }
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, module)| module);
    let test = format!("{module}::{name}");
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args(["--exact", &test, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1");
    match rust_log {
        Some(value) => command.env("RUST_LOG", value),
        None => command.env_remove("RUST_LOG"),
    };
    let output = command.output().expect("child test runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child {test} failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn refused(config: &LoggingConfig, rust_log: Option<&str>) -> LoggingInitError {
    match Logging::from_config(config).init_with_rust_log(
        rust_log.map(OsString::from),
        StartupNotes::without_config_file(),
    ) {
        Err(error) => error,
        Ok(_) => panic!("initialization should be refused"),
    }
}

/// An invalid section is refused before anything is installed.
#[test]
fn an_invalid_section_is_refused() {
    let silent = LoggingConfig {
        outputs: Vec::new(),
        ..LoggingConfig::default()
    };
    assert!(matches!(
        refused(&silent, None),
        LoggingInitError::Config(LoggingConfigError::NoOutputs)
    ));
}

/// An invalid `RUST_LOG` is refused, naming the directive, before any output is opened.
#[cfg(any(feature = "fmt", feature = "log"))]
#[test]
fn an_invalid_rust_log_is_refused() {
    let config = if cfg!(feature = "fmt") {
        LoggingConfig::default()
    } else {
        LoggingConfig {
            outputs: vec![OutputConfig::Log {}],
            ..LoggingConfig::default()
        }
    };
    let error = refused(&config, Some("info,aster_forge_db=loud"));
    assert!(
        matches!(
            &error,
            LoggingInitError::RustLog(RustLogError::InvalidDirective {
                position: 2,
                problem: crate::DirectiveProblem::UnknownLevel
            })
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("directive 2"), "{error}");
    assert!(!error.to_string().contains("loud"), "{error}");
}

/// Without the output's feature, initialization refuses the section, naming the feature.
#[cfg(not(feature = "fmt"))]
#[test]
fn an_output_not_compiled_in_is_refused() {
    let error = refused(&LoggingConfig::default(), None);
    assert!(
        matches!(
            error,
            LoggingInitError::Config(LoggingConfigError::OutputNotCompiled {
                output: "console",
                feature: "fmt"
            })
        ),
        "{error:?}"
    );
}

/// A file that cannot be opened is refused, naming the path; nothing is installed.
#[cfg(feature = "fmt")]
#[test]
fn an_unopenable_file_is_refused() {
    let temp = crate::output::fmt::tests::TempDir::new("init-unopenable");
    let blocker = temp.path().join("not-a-directory");
    std::fs::write(&blocker, "file").expect("blocker");
    let path = blocker.join("aster.log");
    let config = LoggingConfig {
        outputs: vec![
            OutputConfig::Console {
                format: crate::LogFormat::Text,
            },
            OutputConfig::File {
                path: path.clone(),
                format: crate::LogFormat::Json,
                rotation: crate::Rotation::Never,
                retention: None,
            },
        ],
        ..LoggingConfig::default()
    };
    let error = refused(&config, None);
    assert!(
        matches!(&error, LoggingInitError::File { path: reported, .. } if *reported == path),
        "{error:?}"
    );
    // The path is a typed field, not part of the text; the io error is the source.
    assert_eq!(error.to_string(), "cannot open the log file");
    assert!(std::error::Error::source(&error).is_some(), "{error:?}");
}

/// The `log` target must match the section: required with a `log` output, refused without one.
#[cfg(feature = "log")]
#[test]
fn the_log_target_must_match_the_section() {
    let log_only = LoggingConfig {
        outputs: vec![OutputConfig::Log {}],
        ..LoggingConfig::default()
    };
    assert!(matches!(
        refused(&log_only, None),
        LoggingInitError::LogTargetMissing
    ));

    #[cfg(feature = "fmt")]
    {
        let unused = Logging::from_config(&LoggingConfig::default())
            .log_target(crate::LogTarget::Installed)
            .init_with_rust_log(None, StartupNotes::without_config_file());
        assert!(matches!(unused, Err(LoggingInitError::LogTargetUnused)));
    }
}

/// The fmt outputs start: console and a JSON file, the `RUST_LOG` notice, `log`-only crates
/// bridged, the `RUST_LOG` filter applied, and a second initialization refused.
#[cfg(feature = "fmt")]
#[test]
fn fmt_outputs_start_once() {
    in_child(
        "fmt_outputs_start_once",
        Some("info,quiet_crate=error"),
        || {
            let temp = crate::output::fmt::tests::TempDir::new("init-fmt");
            let path = temp.path().join("logs").join("aster.log");
            let config = LoggingConfig {
                outputs: vec![
                    OutputConfig::Console {
                        format: crate::LogFormat::Text,
                    },
                    OutputConfig::File {
                        path: path.clone(),
                        format: crate::LogFormat::Json,
                        rotation: crate::Rotation::Never,
                        retention: None,
                    },
                ],
                ..LoggingConfig::default()
            };
            let mut notes = StartupNotes::without_config_file();
            notes.info("created config.toml");
            notes.warn("config.toml is readable by other users");
            let guard = Logging::from_config(&config)
                .init(notes)
                .expect("first init");
            crate::info!(attempt = 1_u32, "service started");
            log::info!(target: "reqwest::connect", "starting new connection");
            log::warn!(target: "quiet_crate", "filtered by RUST_LOG");

            let second = Logging::from_config(&config).init(StartupNotes::without_config_file());
            assert!(
                matches!(second, Err(LoggingInitError::LogLoggerInstalled)),
                "{second:?}"
            );
            drop(guard);

            let text = std::fs::read_to_string(&path).expect("log file");
            let lines: Vec<serde_json::Value> = text
                .lines()
                .map(|line| serde_json::from_str(line).expect("JSON line"))
                .collect();
            let messages: Vec<_> = lines
                .iter()
                .map(|line| line["fields"]["message"].as_str().unwrap_or_default())
                .collect();
            assert_eq!(
                messages,
                [
                    "RUST_LOG replaces logging.level and logging.targets",
                    "noted before logging started",
                    "noted before logging started",
                    "service started",
                    "starting new connection",
                ],
                "{text}"
            );
            assert_eq!(lines[0]["fields"]["rust_log"], "info,quiet_crate=error");
            // The startup notes, right after the subscriber, each at its level.
            assert_eq!(lines[1]["level"], "INFO", "{text}");
            assert_eq!(lines[1]["fields"]["note"], "created config.toml");
            assert_eq!(lines[2]["level"], "WARN", "{text}");
            assert_eq!(
                lines[2]["fields"]["note"],
                "config.toml is readable by other users"
            );
            assert_eq!(lines[4]["target"], "reqwest::connect");
        },
    );
}

/// A tracing subscriber installed by someone else refuses initialization.
#[cfg(feature = "fmt")]
#[test]
fn an_installed_subscriber_is_refused() {
    in_child("an_installed_subscriber_is_refused", None, || {
        tracing::subscriber::set_global_default(tracing_subscriber::registry())
            .expect("first subscriber");
        let error = Logging::from_config(&LoggingConfig::default())
            .init(StartupNotes::without_config_file())
            .expect_err("a subscriber is installed");
        assert!(
            matches!(error, LoggingInitError::SubscriberInstalled),
            "{error:?}"
        );
        assert!(error.to_string().contains("already installed"), "{error}");
    });
}

/// A `log` logger that drops everything.
#[cfg(feature = "fmt")]
struct Discard;

#[cfg(feature = "fmt")]
impl log::Log for Discard {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        false
    }
    fn log(&self, _: &log::Record<'_>) {}
    fn flush(&self) {}
}

/// A `log` logger installed by someone else refuses the bridge, and no subscriber is installed.
#[cfg(feature = "fmt")]
#[test]
fn an_installed_log_logger_is_refused() {
    in_child("an_installed_log_logger_is_refused", None, || {
        log::set_boxed_logger(Box::new(Discard)).expect("first logger");
        let error = Logging::from_config(&LoggingConfig::default())
            .init(StartupNotes::without_config_file())
            .expect_err("a logger is installed");
        assert!(
            matches!(error, LoggingInitError::LogLoggerInstalled),
            "{error:?}"
        );
        assert!(!tracing::dispatcher::has_been_set());
    });
}

#[cfg(feature = "log")]
fn log_only() -> LoggingConfig {
    LoggingConfig {
        outputs: vec![OutputConfig::Log {}],
        ..LoggingConfig::default()
    }
}

/// `LogTarget::Logger`: logging installs the bridge, so `log`-only events carry span context too.
#[cfg(feature = "log")]
#[test]
fn an_owned_logger_receives_everything_with_span_context() {
    in_child(
        "an_owned_logger_receives_everything_with_span_context",
        None,
        || {
            let sink = crate::output::log::tests::Lines::new(log::LevelFilter::Trace);
            let guard = Logging::from_config(&log_only())
                .log_target(crate::LogTarget::Logger(Box::new(sink.clone())))
                .init(StartupNotes::without_config_file())
                .expect("init");
            let span = crate::span!(INFO, "migrations", namespace = "drive");
            let _entered = span.enter();
            crate::info!("Applying all pending migrations");
            log::info!(target: "reqwest::connect", "starting new connection");
            crate::debug!("below the default level");
            drop(guard);
            assert_eq!(
                sink.lines(),
                [
                    format!(
                        "INFO {} migrations: Applying all pending migrations migrations.namespace=drive",
                        module_path!()
                    ),
                    "INFO reqwest::connect migrations: starting new connection \
                     migrations.namespace=drive"
                        .to_owned(),
                ]
            );
        },
    );
}

/// `LogTarget::Installed`: forwards to the product's installed logger; `log`-only events reach it
/// directly, without span context.
#[cfg(feature = "log")]
#[test]
fn an_installed_logger_receives_events_directly() {
    in_child("an_installed_logger_receives_events_directly", None, || {
        let sink = crate::output::log::tests::Lines::new(log::LevelFilter::Info);
        log::set_boxed_logger(Box::new(sink.clone())).expect("product logger");
        log::set_max_level(log::LevelFilter::Info);
        let guard = Logging::from_config(&log_only())
            .log_target(crate::LogTarget::Installed)
            .init(StartupNotes::without_config_file())
            .expect("init");
        let span = crate::span!(INFO, "migrations", namespace = "drive");
        let _entered = span.enter();
        crate::info!("Applying all pending migrations");
        log::info!(target: "reqwest::connect", "starting new connection");
        drop(guard);
        assert_eq!(
            sink.lines(),
            [
                format!(
                    "INFO {} migrations: Applying all pending migrations migrations.namespace=drive",
                    module_path!()
                ),
                "INFO reqwest::connect starting new connection".to_owned(),
            ]
        );
    });
}

/// `LogTarget::Installed` without an installed logger is refused, and no subscriber is installed.
#[cfg(feature = "log")]
#[test]
fn installed_without_a_logger_is_refused() {
    in_child("installed_without_a_logger_is_refused", None, || {
        let error = Logging::from_config(&log_only())
            .log_target(crate::LogTarget::Installed)
            .init(StartupNotes::without_config_file())
            .expect_err("no logger installed");
        assert!(
            matches!(error, LoggingInitError::LogLoggerMissing),
            "{error:?}"
        );
        assert!(!tracing::dispatcher::has_been_set());
    });
}

/// A refused initialization loses no note: they are printed to stderr, one per line.
#[cfg(any(feature = "fmt", feature = "log"))]
#[test]
fn a_refused_initialization_prints_the_notes_to_stderr() {
    let stderr = in_child(
        "a_refused_initialization_prints_the_notes_to_stderr",
        None,
        || {
            let silent = LoggingConfig {
                outputs: Vec::new(),
                ..LoggingConfig::default()
            };
            let mut notes = StartupNotes::without_config_file();
            notes.info("created config.toml");
            notes.warn("config.toml is readable by other users");
            let refused = Logging::from_config(&silent).init(notes);
            assert!(matches!(
                refused,
                Err(LoggingInitError::Config(LoggingConfigError::NoOutputs))
            ));
        },
    );
    if std::env::var_os(CHILD).is_none() {
        assert!(
            stderr.contains(
                "info: created config.toml\nwarn: config.toml is readable by other users\n"
            ),
            "{stderr}"
        );
    }
}

/// A note the configured filter drops (INFO under `level = "warn"`) is not lost: it goes to
/// stderr, and the note the filter keeps goes to the log only.
#[cfg(feature = "fmt")]
#[test]
fn notes_the_filter_drops_go_to_stderr() {
    let stderr = in_child("notes_the_filter_drops_go_to_stderr", None, || {
        let temp = crate::output::fmt::tests::TempDir::new("init-notes-filtered");
        let path = temp.path().join("aster.log");
        let config = LoggingConfig {
            level: crate::LevelFilter::Warn,
            outputs: vec![OutputConfig::File {
                path: path.clone(),
                format: crate::LogFormat::Json,
                rotation: crate::Rotation::Never,
                retention: None,
            }],
            ..LoggingConfig::default()
        };
        let mut notes = StartupNotes::without_config_file();
        notes.info("created config.toml");
        notes.warn("config.toml is readable by other users");
        let guard = Logging::from_config(&config).init(notes).expect("init");
        drop(guard);
        let text = std::fs::read_to_string(&path).expect("log file");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON line"))
            .collect();
        assert_eq!(lines.len(), 1, "{text}");
        assert_eq!(lines[0]["level"], "WARN");
        assert_eq!(
            lines[0]["fields"]["note"],
            "config.toml is readable by other users"
        );
    });
    if std::env::var_os(CHILD).is_none() {
        assert!(stderr.contains("info: created config.toml\n"), "{stderr}");
        assert!(!stderr.contains("readable by other users"), "{stderr}");
    }
}
