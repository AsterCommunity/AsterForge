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

            // Both the subscriber and the bridge are installed now; the subscriber is checked
            // before the bridge is touched, so a repeated init reports it first.
            let second = Logging::from_config(&config).init(StartupNotes::without_config_file());
            assert!(
                matches!(second, Err(LoggingInitError::SubscriberInstalled)),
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

/// A tracing subscriber installed by someone else refuses initialization, and no global `log`
/// logger is left behind: a `log` logger can still be installed afterwards.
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
        assert!(
            log::set_boxed_logger(Box::new(Discard)).is_ok(),
            "a failed init must not leave the global log bridge installed"
        );
    });
}

/// A scoped subscriber (`with_default`) is not a global one and does not refuse init.
#[cfg(feature = "fmt")]
#[test]
fn a_scoped_subscriber_does_not_block_init() {
    in_child("a_scoped_subscriber_does_not_block_init", None, || {
        tracing::subscriber::with_default(tracing_subscriber::registry(), || {
            let _guard = Logging::from_config(&LoggingConfig::default())
                .init(StartupNotes::without_config_file())
                .expect("a scoped subscriber is not a global subscriber");
            assert!(tracing::dispatcher::has_been_set());
        });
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

/// A healthy init has zero sink health and prints nothing on stderr: a console and a file
/// output writing events drop no line and refuse no write.
#[cfg(feature = "fmt")]
#[test]
fn a_healthy_init_reports_zero_sink_health() {
    let stderr = in_child("a_healthy_init_reports_zero_sink_health", None, || {
        let temp = crate::output::fmt::tests::TempDir::new("init-sink-health");
        let config = LoggingConfig {
            outputs: vec![
                OutputConfig::Console {
                    format: crate::LogFormat::Text,
                },
                OutputConfig::File {
                    path: temp.path().join("aster.log"),
                    format: crate::LogFormat::Text,
                    rotation: crate::Rotation::Never,
                    retention: None,
                },
            ],
            ..LoggingConfig::default()
        };
        let guard = Logging::from_config(&config)
            .init(StartupNotes::without_config_file())
            .expect("init");
        crate::info!(attempt = 1_u32, "service started");
        assert_eq!(guard.sink_health(), crate::SinkHealth::default());
        drop(guard);
    });
    if std::env::var_os(CHILD).is_none() {
        assert!(stderr.is_empty(), "no sink report when healthy:\n{stderr}");
    }
}

/// `sink_health` sums the counters of every configured fmt output.
#[cfg(feature = "fmt")]
#[test]
fn sink_health_sums_the_fmt_outputs() {
    use std::io::Write as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use crate::SinkHealth;
    use crate::output::fmt::sink::{Target, spawn};

    struct Refuses(Arc<AtomicU64>);

    impl std::io::Write for Refuses {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Err(std::io::Error::other("disk full"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let (mut queue_a, output_a) = spawn(Refuses(Arc::new(AtomicU64::new(0))), Target::Stdout, 16);
    let (mut queue_b, output_b) = spawn(
        Refuses(Arc::new(AtomicU64::new(0))),
        Target::File(std::path::PathBuf::from("b.log")),
        16,
    );
    queue_a.write_all(b"one\n").expect("queued");
    queue_b.write_all(b"two\n").expect("queued");
    let deadline = Instant::now() + Duration::from_secs(10);
    while output_a.health().write_errors < 1 || output_b.health().write_errors < 1 {
        assert!(
            Instant::now() < deadline,
            "the workers did not refuse the writes"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let guard = super::LoggingGuard {
        writers: vec![output_a, output_b],
        #[cfg(feature = "log")]
        log_sink: None,
    };
    assert_eq!(
        guard.sink_health(),
        SinkHealth {
            dropped_lines: 0,
            write_errors: 2
        },
        "one refused write from each output"
    );
    drop(queue_a);
    drop(queue_b);
}

/// A refused write reports once when the run starts and once when the sink writes again, with
/// the run's failed-write count; repeats inside the run print nothing.
#[cfg(feature = "fmt")]
#[test]
fn a_refused_write_reports_on_stderr_at_the_edge() {
    let stderr = in_child(
        "a_refused_write_reports_on_stderr_at_the_edge",
        None,
        || {
            use std::io::Write as _;
            use std::sync::Arc;
            use std::sync::atomic::{AtomicU64, Ordering};

            use crate::output::fmt::sink::{DropWatch, ReportingWriter, Target};

            struct Flaky {
                calls: u32,
            }

            impl std::io::Write for Flaky {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    self.calls = self.calls.saturating_add(1);
                    if self.calls <= 3 {
                        Err(std::io::Error::other("disk full"))
                    } else {
                        Ok(buf.len())
                    }
                }

                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }

            let errors = Arc::new(AtomicU64::new(0));
            let target = Target::File(std::path::PathBuf::from("/var/log/aster/aster.log"));
            let drops = Arc::new(DropWatch::new(16, target.clone()));
            let mut writer =
                ReportingWriter::new(Flaky { calls: 0 }, target, Arc::clone(&errors), drops);
            assert!(writer.write_all(b"line\n").is_err());
            assert!(writer.write_all(b"line\n").is_err());
            // A successful flush ends no write-failure run: a file's flush is a no-op on Unix.
            writer.flush().expect("flush");
            assert!(writer.write_all(b"line\n").is_err());
            writer.write_all(b"line\n").expect("the sink writes again");
            assert_eq!(errors.load(Ordering::Relaxed), 3);
        },
    );
    if std::env::var_os(CHILD).is_none() {
        let failed = stderr
            .matches(
                "writing to the log file \"/var/log/aster/aster.log\" failed; lines are dropped \
                 until it recovers: disk full",
            )
            .count();
        assert_eq!(
            failed, 1,
            "one line for the first failure of the run:\n{stderr}"
        );
        let recovered = stderr
            .matches(
                "writing to the log file \"/var/log/aster/aster.log\" works again after 3 failed \
                 writes",
            )
            .count();
        assert_eq!(recovered, 1, "one line for the recovery:\n{stderr}");
    }
}

/// A refused flush is an output error like a refused write: it counts in `write_errors`, is
/// reported once when the run starts (repeats inside the run are silent), and a successful
/// write ends the run; a later failed flush starts a second run and reports again.
#[cfg(feature = "fmt")]
#[test]
fn a_refused_flush_reports_on_stderr_at_the_edge() {
    let stderr = in_child(
        "a_refused_flush_reports_on_stderr_at_the_edge",
        None,
        || {
            use std::io::Write as _;
            use std::sync::Arc;
            use std::sync::atomic::{AtomicU64, Ordering};

            use crate::output::fmt::sink::{DropWatch, ReportingWriter, Target};

            struct RefusesFlush;

            impl std::io::Write for RefusesFlush {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    Ok(buf.len())
                }

                fn flush(&mut self) -> std::io::Result<()> {
                    Err(std::io::Error::other("disk full"))
                }
            }

            let errors = Arc::new(AtomicU64::new(0));
            let target = Target::Stdout;
            let drops = Arc::new(DropWatch::new(16, target.clone()));
            let mut writer = ReportingWriter::new(RefusesFlush, target, Arc::clone(&errors), drops);
            assert!(writer.flush().is_err());
            assert!(writer.flush().is_err());
            assert_eq!(errors.load(Ordering::Relaxed), 2);
            writer.write_all(b"line\n").expect("the write succeeds");
            assert!(writer.flush().is_err());
            assert!(writer.flush().is_err());
            assert_eq!(errors.load(Ordering::Relaxed), 4);
            writer.write_all(b"line\n").expect("the write succeeds");
        },
    );
    if std::env::var_os(CHILD).is_none() {
        let failures = stderr
            .matches("writing to stdout failed; lines are dropped until it recovers: disk full")
            .count();
        assert_eq!(
            failures, 2,
            "one line for the first failed flush of each run:\n{stderr}"
        );
        let recoveries = stderr
            .matches("writing to stdout works again after 2 failed writes")
            .count();
        assert_eq!(recoveries, 2, "a successful write ends each run:\n{stderr}");
    }
}

/// A full queue reports its first dropped lines once on stderr, with the queue's capacity; a
/// later drop episode prints nothing more (the counter keeps the running total).
#[cfg(feature = "fmt")]
#[test]
fn a_full_queue_reports_on_stderr_once() {
    let stderr = in_child("a_full_queue_reports_on_stderr_once", None, || {
        use std::io::Write as _;
        use std::sync::mpsc;

        use crate::output::fmt::sink::{Target, spawn};

        /// Blocks the worker inside every write and reports which one it is on, so the queue
        /// (capacity one) fills deterministically.
        struct Blocks {
            entered: mpsc::Sender<u32>,
            release: mpsc::Receiver<()>,
            calls: u32,
        }

        impl std::io::Write for Blocks {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.calls = self.calls.saturating_add(1);
                self.entered.send(self.calls).expect("entered");
                self.release.recv().expect("release");
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (entered, entered_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let (mut queue, output) = spawn(
            Blocks {
                entered,
                release: release_rx,
                calls: 0,
            },
            Target::Stdout,
            1,
        );
        queue.write_all(b"one\n").expect("queued");
        assert_eq!(entered_rx.recv().expect("the first write"), 1);
        queue.write_all(b"two\n").expect("queued");
        queue.write_all(b"three\n").expect("lossy queue answers ok");
        queue.write_all(b"four\n").expect("lossy queue answers ok");
        assert_eq!(output.health().dropped_lines, 2);
        release.send(()).expect("release");
        assert_eq!(
            entered_rx.recv().expect("the second write"),
            2,
            "the worker reports the drop before its next write"
        );
        queue.write_all(b"five\n").expect("queued");
        queue.write_all(b"six\n").expect("lossy queue answers ok");
        assert_eq!(output.health().dropped_lines, 3);
        release.send(()).expect("release");
        assert_eq!(entered_rx.recv().expect("the third write"), 3);
        release.send(()).expect("release");
        drop(queue);
        drop(output);
    });
    if std::env::var_os(CHILD).is_none() {
        let first = stderr
            .matches(
                "log output \"console\" dropped lines: the queue is full (capacity 1), \
                 dropped_lines=2",
            )
            .count();
        assert_eq!(first, 1, "one line for the first drop ever:\n{stderr}");
        assert_eq!(
            stderr.matches("dropped lines: the queue is full").count(),
            1,
            "the later drop episode prints nothing more:\n{stderr}"
        );
    }
}
