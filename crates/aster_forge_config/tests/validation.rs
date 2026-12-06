//! Compile-time and runtime checks for the configuration validation contract.

use std::error::Error as _;

use aster_forge_config::{ConfigCoreError, ConfigSections, ValidatableConfig, ValidateConfig};

/// A section's own refusal, carried as the source of [`ConfigCoreError::InvalidSection`].
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Refused(&'static str);

/// A loader's own failure, carried as the source of [`ConfigCoreError::Load`].
#[derive(Debug, thiserror::Error)]
#[error("unreadable")]
struct Unreadable;

#[derive(Debug)]
struct ValidSection;

impl ValidatableConfig for ValidSection {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct InvalidSection;

impl ValidatableConfig for InvalidSection {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Err(ConfigCoreError::invalid_section(
            "test",
            Refused("invalid section"),
        ))
    }
}

#[derive(Debug, ValidateConfig)]
struct TestConfig {
    valid: ValidSection,
    invalid: InvalidSection,
}

#[derive(Debug, ValidateConfig)]
struct GenericConfig<T> {
    section: T,
}

impl<T: ValidatableConfig> ValidatableConfig for GenericConfig<T> {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

impl ValidatableConfig for TestConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        let _ = &self.valid;
        Ok(())
    }
}

#[test]
fn derive_validates_every_named_section() {
    let config = TestConfig {
        valid: ValidSection,
        invalid: InvalidSection,
    };
    let error = config.validate_sections().unwrap_err();
    assert_eq!(error.to_string(), "invalid test configuration");
    assert_eq!(error.source().unwrap().to_string(), "invalid section");
}

#[test]
fn loader_runs_sections_then_root_validation() {
    let result = aster_forge_config::load_config(|| {
        Ok::<_, Unreadable>(TestConfig {
            valid: ValidSection,
            invalid: InvalidSection,
        })
    });
    assert!(matches!(
        result,
        Err(ConfigCoreError::InvalidSection {
            section: "test",
            ..
        })
    ));
}

#[test]
fn loader_failure_is_the_source_of_a_load_error() {
    let result = aster_forge_config::load_config(|| Err::<TestConfig, _>(Unreadable));
    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "the configuration could not be loaded");
    let ConfigCoreError::Load(source) = &error else {
        panic!("unexpected {error:?}");
    };
    assert!(source.downcast_ref::<Unreadable>().is_some());
}

#[test]
fn derive_preserves_generic_parameters() {
    let config = GenericConfig {
        section: ValidSection,
    };
    assert!(config.validate_sections().is_ok());
}

#[test]
fn loader_propagates_root_rules_after_successful_sections() {
    #[derive(Debug, ValidateConfig)]
    struct Root {
        section: ValidSection,
    }
    impl ValidatableConfig for Root {
        fn validate(&self) -> aster_forge_config::Result<()> {
            Err(ConfigCoreError::invalid_section(
                "root",
                Refused("cross-section rule"),
            ))
        }
    }
    let result = aster_forge_config::load_config(|| {
        Ok::<_, Unreadable>(Root {
            section: ValidSection,
        })
    });
    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "invalid root configuration");
    assert_eq!(error.source().unwrap().to_string(), "cross-section rule");
}
