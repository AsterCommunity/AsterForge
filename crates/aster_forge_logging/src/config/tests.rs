//! `LoggingConfig`: its serde shape and its rules.

use std::num::NonZeroU32;

use super::is_module_path;
use crate::{
    DEFAULT_RETENTION, LevelFilter, LogFormat, LoggingConfig, LoggingConfigError, OutputConfig,
    Retention, Rotation,
};

fn parse(json: &str) -> Result<LoggingConfig, serde_json::Error> {
    serde_json::from_str(json)
}

fn file(path: &str, rotation: Rotation, retention: Option<Retention>) -> OutputConfig {
    OutputConfig::File {
        path: path.into(),
        format: LogFormat::Text,
        rotation,
        retention,
    }
}

fn with_outputs(outputs: Vec<OutputConfig>) -> LoggingConfig {
    LoggingConfig {
        outputs,
        ..LoggingConfig::default()
    }
}

fn files(count: u32) -> Retention {
    Retention::Files(NonZeroU32::new(count).expect("positive"))
}

/// An empty section is the default: INFO, no targets, one text console output.
#[test]
fn an_empty_section_is_the_default() {
    let config = parse("{}").expect("empty section");
    assert_eq!(config, LoggingConfig::default());
    assert_eq!(config.level, LevelFilter::Info);
    assert_eq!(
        config.outputs,
        [OutputConfig::Console {
            format: LogFormat::Text
        }]
    );
    assert_eq!(DEFAULT_RETENTION, files(5));
}

/// The documented full section parses into typed values and serializes back to itself.
#[test]
fn a_full_section_round_trips() {
    let json = r#"{
        "level": "warn",
        "targets": {"aster_forge_db": "debug", "sea_orm_migration::migrator": "off"},
        "outputs": [
            {"kind": "console", "format": "json"},
            {"kind": "file", "path": "logs/aster.log", "format": "json", "rotation": "hourly", "retention": 7},
            {"kind": "file", "path": "logs/all.log", "retention": "all"},
            {"kind": "file", "path": "logs/once.log", "rotation": "never"},
            {"kind": "log"}
        ]
    }"#;
    let config = parse(json).expect("full section");
    assert_eq!(config.level, LevelFilter::Warn);
    assert_eq!(
        config.targets["sea_orm_migration::migrator"],
        LevelFilter::Off
    );
    assert_eq!(
        config.outputs[1],
        OutputConfig::File {
            path: "logs/aster.log".into(),
            format: LogFormat::Json,
            rotation: Rotation::Hourly,
            retention: Some(files(7)),
        }
    );
    assert_eq!(
        config.outputs[2],
        file("logs/all.log", Rotation::Daily, Some(Retention::All))
    );
    assert_eq!(
        config.outputs[3],
        file("logs/once.log", Rotation::Never, None)
    );
    assert_eq!(config.outputs[4], OutputConfig::Log {});

    let round_trip = serde_json::to_string(&config).expect("serializes");
    assert_eq!(parse(&round_trip).expect("parses back"), config);
}

/// Values the enums don't name, unknown keys (the earlier shape included) and a bad retention are
/// refused while parsing.
#[test]
fn unknown_values_and_keys_are_refused_at_parse() {
    for json in [
        r#"{"level": "verbose"}"#,
        r#"{"level": "info,aster_forge_db=debug"}"#,
        r#"{"targets": {"aster_forge_db": "loud"}}"#,
        r#"{"format": "json"}"#,
        r#"{"file": "logs/aster.log", "enable_rotation": true, "max_backups": 5}"#,
        r#"{"outputs": [{"kind": "console", "format": "jsno"}]}"#,
        r#"{"outputs": [{"kind": "syslog"}]}"#,
        r#"{"outputs": [{"kind": "log", "format": "json"}]}"#,
        r#"{"outputs": [{"kind": "console", "path": "x.log"}]}"#,
        r#"{"outputs": [{"kind": "file"}]}"#,
        r#"{"outputs": [{"kind": "file", "path": "a.log", "rotation": "weekly"}]}"#,
        r#"{"outputs": [{"kind": "file", "path": "a.log", "retention": 0}]}"#,
        r#"{"outputs": [{"kind": "file", "path": "a.log", "retention": -1}]}"#,
        r#"{"outputs": [{"kind": "file", "path": "a.log", "retention": 4294967296}]}"#,
        r#"{"outputs": [{"kind": "file", "path": "a.log", "retention": "none"}]}"#,
    ] {
        assert!(parse(json).is_err(), "{json} should be refused");
    }
    let error = parse(r#"{"outputs": [{"kind": "file", "path": "a.log", "retention": 0}]}"#)
        .expect_err("zero retention");
    assert!(
        error
            .to_string()
            .contains("positive number of files or \"all\""),
        "{error}"
    );
    // The largest count parses.
    assert!(
        parse(r#"{"outputs": [{"kind": "file", "path": "a.log", "retention": 4294967295}]}"#)
            .is_ok()
    );
}

/// Each rule, at its boundary.
#[test]
fn validate_refuses_each_broken_rule() {
    let cases = [
        (with_outputs(Vec::new()), LoggingConfigError::NoOutputs),
        (
            with_outputs(vec![
                OutputConfig::Console {
                    format: LogFormat::Text,
                },
                OutputConfig::Console {
                    format: LogFormat::Json,
                },
            ]),
            LoggingConfigError::DuplicateOutput { output: "console" },
        ),
        (
            with_outputs(vec![
                file("logs/a.log", Rotation::Daily, None),
                file("logs/a.log", Rotation::Hourly, None),
            ]),
            LoggingConfigError::DuplicateFile {
                first: "logs/a.log".into(),
                second: "logs/a.log".into(),
            },
        ),
        (
            with_outputs(vec![
                file("a.log", Rotation::Never, None),
                file("./a.log", Rotation::Never, None),
            ]),
            LoggingConfigError::DuplicateFile {
                first: "a.log".into(),
                second: "./a.log".into(),
            },
        ),
        (
            with_outputs(vec![
                file("logs/a.log", Rotation::Daily, None),
                file("logs/x/.././a.log", Rotation::Daily, None),
            ]),
            LoggingConfigError::DuplicateFile {
                first: "logs/a.log".into(),
                second: "logs/x/.././a.log".into(),
            },
        ),
        (
            with_outputs(vec![file("logs/aster.", Rotation::Daily, None)]),
            LoggingConfigError::FilePath {
                path: "logs/aster.".into(),
            },
        ),
        (
            with_outputs(vec![file("aster..", Rotation::Never, None)]),
            LoggingConfigError::FilePath {
                path: "aster..".into(),
            },
        ),
        (
            with_outputs(vec![file("logs/", Rotation::Daily, None)]),
            LoggingConfigError::FilePath {
                path: "logs/".into(),
            },
        ),
        (
            with_outputs(vec![file("..", Rotation::Daily, None)]),
            LoggingConfigError::FilePath { path: "..".into() },
        ),
        (
            with_outputs(vec![file("", Rotation::Daily, None)]),
            LoggingConfigError::FilePath { path: "".into() },
        ),
        (
            with_outputs(vec![file("a.log", Rotation::Never, Some(files(1)))]),
            LoggingConfigError::RetentionWithoutRotation {
                path: "a.log".into(),
            },
        ),
        (
            with_outputs(vec![file("a.log", Rotation::Never, Some(Retention::All))]),
            LoggingConfigError::RetentionWithoutRotation {
                path: "a.log".into(),
            },
        ),
    ];
    for (config, expected) in cases {
        if config.outputs.iter().all(OutputConfig::is_compiled) {
            assert_eq!(config.validate(), Err(expected));
        }
    }

    let mut config = LoggingConfig::default();
    config
        .targets
        .insert("aster forge".to_owned(), LevelFilter::Debug);
    assert_eq!(
        config.validate(),
        Err(LoggingConfigError::Target {
            target: "aster forge".to_owned()
        })
    );
}

/// Valid sections pass: distinct files, retention with rotation, one of each output.
#[cfg(all(feature = "fmt", feature = "log"))]
#[test]
fn valid_sections_pass() {
    let mut config = with_outputs(vec![
        OutputConfig::Console {
            format: LogFormat::Json,
        },
        file("logs/a.log", Rotation::Daily, Some(files(1))),
        file("logs/b.log", Rotation::Never, None),
        file("b.log", Rotation::Hourly, Some(Retention::All)),
        OutputConfig::Log {},
    ]);
    config
        .targets
        .insert("sqlx::query".to_owned(), LevelFilter::Warn);
    assert_eq!(config.validate(), Ok(()));
}

/// Two file outputs whose paths normalize to the same file are refused, naming both as written;
/// different files pass.
#[cfg(feature = "fmt")]
#[test]
fn equivalent_paths_are_one_file() {
    let error = with_outputs(vec![
        file("a.log", Rotation::Never, None),
        file("./a.log", Rotation::Never, None),
    ])
    .validate()
    .expect_err("one file");
    assert!(
        error.to_string().contains("`a.log` and `./a.log`"),
        "{error}"
    );
    for distinct in [
        ["a.log", "b.log"],
        ["logs/a.log", "a.log"],
        ["../a.log", "a.log"],
        ["/a.log", "a.log"],
    ] {
        let outputs = distinct
            .iter()
            .map(|path| file(path, Rotation::Never, None))
            .collect();
        assert_eq!(with_outputs(outputs).validate(), Ok(()), "{distinct:?}");
    }
}

/// A rotating output with retention cleanup refuses a neighbour in the same directory whose
/// files its pattern matches, whichever comes first; the error names both outputs. Each pair is
/// (the pruning output, its victim).
#[cfg(feature = "fmt")]
#[test]
fn retention_never_reaches_another_outputs_files() {
    let refused = [
        // The reported case: a fixed file named like a rotated one, default retention included.
        (
            file("logs/aster.log", Rotation::Daily, Some(files(1))),
            file("logs/aster.2020-01-01.log", Rotation::Never, None),
        ),
        (
            file("logs/aster.log", Rotation::Daily, None),
            file("logs/./aster.2020-01-01.log", Rotation::Never, None),
        ),
        (
            file("aster.log", Rotation::Hourly, Some(files(3))),
            file("./aster.2020-01-01-23.log", Rotation::Never, None),
        ),
        (
            file("logs/aster", Rotation::Daily, None),
            file("logs/aster.2020-01-01", Rotation::Never, None),
        ),
        // The same directory spelled another way.
        (
            file("logs/aster.log", Rotation::Daily, None),
            file("logs/x/../aster.2020-01-01.log", Rotation::Never, None),
        ),
        // Directories that are one when the working directory is /srv/app, which validation
        // does not read: absolute against relative, and a different number of leading `..`.
        (
            file("logs/aster.log", Rotation::Daily, None),
            file("/srv/app/logs/aster.2020-01-01.log", Rotation::Never, None),
        ),
        (
            file("/srv/app/logs/aster.log", Rotation::Daily, Some(files(2))),
            file("logs/aster.2020-01-01.log", Rotation::Never, None),
        ),
        (
            file("logs/aster.log", Rotation::Daily, None),
            file("../app/logs/aster.2020-01-01.log", Rotation::Never, None),
        ),
    ];
    let path_of = |output: &OutputConfig| match output {
        OutputConfig::File { path, .. } => path.clone(),
        other => panic!("{other:?} is not a file output"),
    };
    for (pruning_output, other_output) in refused {
        let (pruning, other) = (path_of(&pruning_output), path_of(&other_output));
        for outputs in [
            vec![pruning_output.clone(), other_output.clone()],
            vec![other_output.clone(), pruning_output.clone()],
        ] {
            let error = with_outputs(outputs.clone())
                .validate()
                .expect_err(&format!("{outputs:?} overlap"));
            assert_eq!(
                error,
                LoggingConfigError::RetentionDeletesOtherOutput {
                    path: pruning.clone(),
                    other: other.clone(),
                },
                "{outputs:?}"
            );
            let message = error.to_string();
            assert!(
                message.contains(&format!("`{}`", pruning.display()))
                    && message.contains(&format!("`{}`", other.display()))
                    && message.contains("write both directories the same way")
                    && message.contains("retention = \"all\""),
                "{message}"
            );
        }
    }
}

/// Outputs retention cannot reach pass: neighbours that are not dated names, other directories
/// validation can tell apart, retention "all", and names that cannot meet.
#[cfg(feature = "fmt")]
#[test]
fn retention_leaves_distinct_outputs_alone() {
    let allowed = [
        // Neighbours that share the stem and extension but are not dated names.
        vec![
            file("logs/aster.log", Rotation::Daily, Some(files(1))),
            file("logs/aster.backup.log", Rotation::Never, None),
            file("logs/aster.log.bak", Rotation::Never, None),
            file("logs/aster.2020-13-01.log", Rotation::Never, None),
        ],
        // The same dated name in another directory, spelled so validation can tell.
        vec![
            file("logs/aster.log", Rotation::Daily, None),
            file("archive/aster.2020-01-01.log", Rotation::Never, None),
        ],
        vec![
            file("/var/log/aster.log", Rotation::Daily, None),
            file("/srv/aster.2020-01-01.log", Rotation::Never, None),
        ],
        vec![
            file("../a/aster.log", Rotation::Daily, None),
            file("../b/aster.2020-01-01.log", Rotation::Never, None),
        ],
        // Absolute and relative are fine when the names cannot meet.
        vec![
            file("logs/aster.log", Rotation::Daily, None),
            file("/srv/app/logs/audit.log", Rotation::Never, None),
        ],
        // Retention "all" deletes nothing.
        vec![
            file("logs/aster.log", Rotation::Daily, Some(Retention::All)),
            file("logs/aster.2020-01-01.log", Rotation::Never, None),
        ],
        // A daily and an hourly output of different names, and of the same stem with another
        // extension.
        vec![
            file("logs/aster.log", Rotation::Daily, None),
            file("logs/audit.log", Rotation::Hourly, None),
            file("logs/aster.json", Rotation::Hourly, Some(files(2))),
        ],
    ];
    for outputs in allowed {
        assert_eq!(
            with_outputs(outputs.clone()).validate(),
            Ok(()),
            "{outputs:?}"
        );
    }
}

/// An output whose feature is off is refused, naming the feature.
#[test]
fn an_output_not_compiled_in_names_its_feature() {
    let outputs = [
        OutputConfig::Console {
            format: LogFormat::Text,
        },
        file("a.log", Rotation::Daily, None),
        OutputConfig::Log {},
    ];
    for output in outputs {
        let result = with_outputs(vec![output.clone()]).validate();
        if output.is_compiled() {
            assert_eq!(result, Ok(()));
        } else {
            let error = result.expect_err("not compiled");
            assert_eq!(
                error,
                LoggingConfigError::OutputNotCompiled {
                    output: output.kind(),
                    feature: output.feature(),
                }
            );
            assert!(
                error
                    .to_string()
                    .contains(&format!("enable the `{}` feature", output.feature())),
                "{error}"
            );
        }
    }
    assert_eq!(
        OutputConfig::Console {
            format: LogFormat::Text
        }
        .is_compiled(),
        cfg!(feature = "fmt")
    );
    assert_eq!(OutputConfig::Log {}.is_compiled(), cfg!(feature = "log"));
}

/// Module paths: identifier segments joined by `::`.
#[test]
fn module_paths() {
    for valid in ["aster_forge_db", "sqlx::query", "_private", "a1::b_2::c3"] {
        assert!(is_module_path(valid), "{valid}");
    }
    for invalid in [
        "", "::a", "a::", "a:::b", "a::::b", "1crate", "a-b", "a b", "a=debug", "a,b", "a[span]",
        "a{field}", "ünicode",
    ] {
        assert!(!is_module_path(invalid), "{invalid}");
    }
}
