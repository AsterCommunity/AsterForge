//! The logging section's validation through the config contract.

use aster_forge_logging::{LevelFilter, LoggingConfig, OutputConfig, Rotation};

use crate::{ConfigCoreError, ValidatableConfig};

/// The logging crate's own refusal: the source of the `logging` section error.
fn message(config: &LoggingConfig) -> String {
    match ValidatableConfig::validate(config) {
        Err(ConfigCoreError::InvalidSection {
            section: "logging",
            source,
        }) => {
            assert!(
                source
                    .downcast_ref::<aster_forge_logging::LoggingConfigError>()
                    .is_some()
            );
            source.to_string()
        }
        other => panic!("expected an invalid logging section, got {other:?}"),
    }
}

/// The logging crate's rules, each reported as an invalid value naming the key to fix.
#[test]
fn the_logging_rules_are_invalid_values() {
    let silent = LoggingConfig {
        outputs: Vec::new(),
        ..LoggingConfig::default()
    };
    assert!(message(&silent).contains("logging.outputs is empty"));

    let mut bad_target = LoggingConfig::default();
    bad_target
        .targets
        .insert("not a target".to_owned(), LevelFilter::Debug);
    // The key is named by its position, never echoed (#307 R3).
    let refused = message(&bad_target);
    assert!(refused.contains("logging.targets key 1"), "{refused}");
    assert!(!refused.contains("not a target"), "{refused}");

    let kept_without_rotation = LoggingConfig {
        outputs: vec![OutputConfig::File {
            path: "logs/service.log".into(),
            format: aster_forge_logging::LogFormat::Json,
            rotation: Rotation::Never,
            retention: Some(aster_forge_logging::Retention::All),
        }],
        ..LoggingConfig::default()
    };
    assert!(message(&kept_without_rotation).contains("retention without rotation"));
}

/// The default section (one console output, compiled in by the dev-dependency) and an absent
/// optional one pass.
#[test]
fn default_and_absent_sections_pass() {
    ValidatableConfig::validate(&LoggingConfig::default()).expect("default");
    ValidatableConfig::validate(&None::<LoggingConfig>).expect("absent");
}
