//! The filter from config and from `RUST_LOG`.

use std::ffi::OsString;

use tracing::Level;

use super::{DirectiveProblem, Filter, RustLogError};
use crate::ModulePathProblem;
use crate::{LevelFilter, LoggingConfig};

fn config(level: LevelFilter, targets: &[(&str, LevelFilter)]) -> LoggingConfig {
    LoggingConfig {
        level,
        targets: targets
            .iter()
            .map(|(target, level)| ((*target).to_owned(), *level))
            .collect(),
        ..LoggingConfig::default()
    }
}

/// The config filter: the default level, and per-target levels by longest module-path prefix.
#[test]
fn the_config_filter_matches_targets_by_prefix() {
    let filter = Filter::from_config(&config(
        LevelFilter::Info,
        &[
            ("aster_forge_db", LevelFilter::Trace),
            ("aster_forge_db::retry", LevelFilter::Error),
        ],
    ))
    .to_targets();
    assert!(filter.would_enable("product", &Level::INFO));
    assert!(!filter.would_enable("product", &Level::DEBUG));
    assert!(filter.would_enable("aster_forge_db::transaction", &Level::TRACE));
    assert!(!filter.would_enable("aster_forge_db::retry", &Level::WARN));
    assert!(filter.would_enable("aster_forge_db::retry", &Level::ERROR));
}

/// `RUST_LOG` lists: a bare level, `target=level` pairs, case-insensitive levels, spaces and empty
/// directives tolerated.
#[test]
fn rust_log_lists_parse() {
    let filter = Filter::from_rust_log(" WARN , aster_forge_db=Debug,,sqlx::query = off ,")
        .expect("valid list");
    assert_eq!(
        filter,
        Filter {
            default: Some(LevelFilter::Warn),
            targets: vec![
                ("aster_forge_db".to_owned(), LevelFilter::Debug),
                ("sqlx::query".to_owned(), LevelFilter::Off),
            ],
        }
    );
    assert_eq!(filter.max_level(), LevelFilter::Debug);
    let targets = filter.to_targets();
    assert!(targets.would_enable("product", &Level::WARN));
    assert!(!targets.would_enable("product", &Level::INFO));
    assert!(!targets.would_enable("sqlx::query", &Level::ERROR));
}

/// Without a bare level, `RUST_LOG` logs only the listed targets, as `EnvFilter` did.
#[test]
fn rust_log_without_a_level_logs_only_its_targets() {
    let filter = Filter::from_rust_log("aster_forge_tasks=trace").expect("valid");
    let targets = filter.to_targets();
    assert!(targets.would_enable("aster_forge_tasks::consumer", &Level::TRACE));
    assert!(!targets.would_enable("product", &Level::ERROR));
    assert_eq!(filter.max_level(), LevelFilter::Trace);
    assert_eq!(
        Filter::from_rust_log(",")
            .expect("only separators")
            .max_level(),
        LevelFilter::Off
    );
}

/// Anything but `level` and `target=level` is refused, naming the directive by position and
/// never echoing it.
#[test]
fn rust_log_refuses_other_syntax() {
    let level = DirectiveProblem::UnknownLevel;
    let target = DirectiveProblem::Target;
    for (value, position, problem) in [
        ("loud", 1, level),
        ("info,aster_forge_db", 2, level),
        ("aster_forge_db=loud", 1, level),
        ("=debug", 1, target(ModulePathProblem::EmptySegment)),
        ("aster_forge_db=", 1, level),
        (
            "a[span]=debug",
            1,
            target(ModulePathProblem::InvalidCharacter),
        ),
        (
            "a[{field}]=debug",
            1,
            target(ModulePathProblem::InvalidCharacter),
        ),
        ("a=debug=trace", 1, level),
        ("a-b=debug", 1, target(ModulePathProblem::InvalidCharacter)),
        (
            "info,a b=debug",
            2,
            target(ModulePathProblem::InvalidCharacter),
        ),
        ("info,,9a=debug", 3, target(ModulePathProblem::LeadingDigit)),
    ] {
        let error = Filter::from_rust_log(value).expect_err(value);
        assert_eq!(
            error,
            RustLogError::InvalidDirective { position, problem },
            "{value}"
        );
        let text = error.to_string();
        assert!(
            !text.contains(value.rsplit(',').next().unwrap_or(value)),
            "{text}"
        );
    }
}

/// `RUST_LOG` wins when it is set and not blank; unset and blank keep the config; non-Unicode is
/// refused.
#[test]
fn resolve_prefers_a_set_rust_log() {
    let section = config(LevelFilter::Debug, &[]);
    let from_config = Filter::from_config(&section);

    assert_eq!(
        Filter::resolve(&section, None),
        Ok((from_config.clone(), None))
    );
    assert_eq!(
        Filter::resolve(&section, Some(OsString::from("  "))),
        Ok((from_config, None))
    );
    let (filter, notice) =
        Filter::resolve(&section, Some(OsString::from("error"))).expect("valid RUST_LOG");
    assert_eq!(filter.max_level(), LevelFilter::Error);
    assert_eq!(notice.as_deref(), Some("error"));
    assert_eq!(
        Filter::resolve(&section, Some(OsString::from("nope"))),
        Err(RustLogError::InvalidDirective {
            position: 1,
            problem: DirectiveProblem::UnknownLevel
        })
    );

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        assert_eq!(
            Filter::resolve(&section, Some(OsString::from_vec(vec![0xff, 0xfe]))),
            Err(RustLogError::NotUnicode)
        );
    }
}

/// The maximum level covers the default and every target; `off` everywhere is `off`.
#[test]
fn max_level_spans_default_and_targets() {
    assert_eq!(
        Filter::from_config(&config(LevelFilter::Off, &[])).max_level(),
        LevelFilter::Off
    );
    assert_eq!(
        Filter::from_config(&config(LevelFilter::Warn, &[("a", LevelFilter::Trace)])).max_level(),
        LevelFilter::Trace
    );
    assert_eq!(
        Filter::from_config(&config(LevelFilter::Info, &[("a", LevelFilter::Error)])).max_level(),
        LevelFilter::Info
    );
}
