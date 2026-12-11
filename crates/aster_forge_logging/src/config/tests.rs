//! `LoggingConfig`: its serde shape and its rules.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::num::NonZeroU32;

use super::check_module_path;
use crate::{
    DEFAULT_RETENTION, LevelFilter, LogFormat, LoggingConfig, LoggingConfigError,
    ModulePathProblem, OutputConfig, Retention, Rotation,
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

/// The documented full section parses into typed values and serializes back to itself; each
/// file shape parses with its defaults.
#[test]
fn a_full_section_round_trips() {
    let json = r#"{
        "level": "warn",
        "targets": {"aster_forge_db": "debug", "sea_orm_migration::migrator": "off"},
        "outputs": [
            {"kind": "console", "format": "json"},
            {"kind": "file", "path": "logs/aster.log", "format": "json", "rotation": "hourly", "retention": 7},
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
    assert_eq!(config.outputs[2], OutputConfig::Log {});
    let round_trip = serde_json::to_string(&config).expect("serializes");
    assert_eq!(parse(&round_trip).expect("parses back"), config);

    for (output, expected) in [
        (
            r#"{"kind": "file", "path": "logs/all.log", "retention": "all"}"#,
            file("logs/all.log", Rotation::Daily, Some(Retention::All)),
        ),
        (
            r#"{"kind": "file", "path": "logs/once.log", "rotation": "never"}"#,
            file("logs/once.log", Rotation::Never, None),
        ),
    ] {
        let config = parse(&format!(r#"{{"outputs": [{output}]}}"#)).expect("file output");
        assert_eq!(config.outputs, [expected]);
    }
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
        // One log file per service: a second file output is refused like a second console,
        // whatever its path.
        (
            with_outputs(vec![
                file("logs/a.log", Rotation::Daily, None),
                file("logs/b.log", Rotation::Hourly, None),
            ]),
            LoggingConfigError::DuplicateOutput { output: "file" },
        ),
        (
            with_outputs(vec![
                file("a.log", Rotation::Never, None),
                file("./a.log", Rotation::Never, None),
            ]),
            LoggingConfigError::DuplicateOutput { output: "file" },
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

    // The refused key is named by its position in sorted order, never echoed.
    let mut config = LoggingConfig::default();
    config
        .targets
        .insert("aster_forge_db".to_owned(), LevelFilter::Debug);
    config
        .targets
        .insert("zz secret-ish key".to_owned(), LevelFilter::Debug);
    let error = config.validate().expect_err("an invalid key");
    assert_eq!(
        error,
        LoggingConfigError::InvalidTarget {
            position: 2,
            problem: ModulePathProblem::InvalidCharacter,
        }
    );
    assert!(!error.to_string().contains("secret-ish"), "{error}");
}

/// Valid sections pass: one output of each kind, and each file shape on its own.
#[cfg(all(feature = "fmt", feature = "log"))]
#[test]
fn valid_sections_pass() {
    for file_output in [
        file("logs/a.log", Rotation::Daily, Some(files(1))),
        file("logs/b.log", Rotation::Never, None),
        file("b", Rotation::Hourly, Some(Retention::All)),
        file("/var/log/aster/./a.log", Rotation::Daily, None),
    ] {
        let mut config = with_outputs(vec![
            OutputConfig::Console {
                format: LogFormat::Json,
            },
            file_output,
            OutputConfig::Log {},
        ]);
        config
            .targets
            .insert("sqlx::query".to_owned(), LevelFilter::Warn);
        assert_eq!(config.validate(), Ok(()), "{config:?}");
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

/// Module paths: identifier segments joined by `::`; each refusal names its problem.
#[test]
fn module_paths() {
    for valid in ["aster_forge_db", "sqlx::query", "_private", "a1::b_2::c3"] {
        assert_eq!(check_module_path(valid), Ok(()), "{valid}");
    }
    for (invalid, problem) in [
        ("", ModulePathProblem::EmptySegment),
        ("::a", ModulePathProblem::EmptySegment),
        ("a::", ModulePathProblem::EmptySegment),
        ("a::::b", ModulePathProblem::EmptySegment),
        ("1crate", ModulePathProblem::LeadingDigit),
        ("a::2b", ModulePathProblem::LeadingDigit),
        ("a:::b", ModulePathProblem::InvalidCharacter),
        ("a-b", ModulePathProblem::InvalidCharacter),
        ("a b", ModulePathProblem::InvalidCharacter),
        ("a=debug", ModulePathProblem::InvalidCharacter),
        ("a,b", ModulePathProblem::InvalidCharacter),
        ("a[span]", ModulePathProblem::InvalidCharacter),
        ("a{field}", ModulePathProblem::InvalidCharacter),
        ("ünicode", ModulePathProblem::InvalidCharacter),
    ] {
        assert_eq!(check_module_path(invalid), Err(problem), "{invalid}");
    }
}
