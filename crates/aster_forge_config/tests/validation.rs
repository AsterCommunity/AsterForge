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

/// Sections pass; the root's cross-section rule refuses.
struct RootRefuses;

impl ConfigSections for RootRefuses {
    fn validate_sections(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

impl ValidatableConfig for RootRefuses {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Err(ConfigCoreError::invalid_section(
            "root",
            Refused("cross-section"),
        ))
    }
}

/// A configuration value built in memory gets both passes through the one entry point (#102): a
/// section's error is caught, and the root's cross-section rules run after the sections pass.
#[test]
fn validate_loaded_runs_sections_then_root_validation() {
    let built = TestConfig {
        valid: ValidSection,
        invalid: InvalidSection,
    };
    // The root alone accepts it: only the section pass refuses it.
    assert!(built.validate().is_ok());
    let error = aster_forge_config::validate_loaded(&built).unwrap_err();
    assert!(
        matches!(
            error,
            ConfigCoreError::InvalidSection {
                section: "test",
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(error.source().unwrap().to_string(), "invalid section");

    assert!(matches!(
        aster_forge_config::validate_loaded(&RootRefuses),
        Err(ConfigCoreError::InvalidSection {
            section: "root",
            ..
        })
    ));
    assert!(
        aster_forge_config::validate_loaded(&GenericConfig {
            section: ValidSection
        })
        .is_ok()
    );
}

#[test]
fn a_loader_failure_is_held_out_of_every_rendering() {
    let result = aster_forge_config::load_config(|| Err::<TestConfig, _>(Unreadable));
    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "loading the configuration failed");
    assert!(error.source().is_none());
    let ConfigCoreError::Load(loader) = &error else {
        panic!("unexpected {error:?}");
    };
    assert!(
        loader.error_type().ends_with("Unreadable"),
        "{}",
        loader.error_type()
    );
    assert_eq!(
        error.operator_detail().to_string(),
        "loading the configuration failed: unreadable"
    );
}

/// A TOML parse error quotes the refused line, so a secret on it would leak through any
/// rendering but the operator's.
#[test]
fn a_toml_parse_error_reaches_only_the_operator_detail() {
    const SENTINEL: &str = "SENTINEL-config-secret";
    let directory = aster_forge_test::temp::TestTempDir::new("config-load-toml");
    let path = directory.join("config.toml");
    std::fs::write(&path, format!("[auth]\nsecret = \"{SENTINEL}\" oops\n")).unwrap();

    let error = aster_forge_config::load_config(|| {
        std::fs::read_to_string(&path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .map(|_| TestConfig {
                valid: ValidSection,
                invalid: InvalidSection,
            })
    })
    .unwrap_err();

    let mut rendered = vec![error.to_string(), format!("{error:?}")];
    let mut cause = error.source();
    while let Some(link) = cause {
        rendered.push(link.to_string());
        rendered.push(format!("{link:?}"));
        cause = link.source();
    }
    for text in &rendered {
        assert!(!text.contains(SENTINEL), "{text}");
    }
    assert!(format!("{error:?}").contains("toml_edit"), "{error:?}");

    let detail = error.operator_detail().to_string();
    assert!(
        detail.starts_with("loading the configuration failed: "),
        "{detail}"
    );
    assert!(detail.contains("line 2, column"), "{detail}");
    // toml_edit quotes the refused line: the value is there, which is why only the operator
    // reads this.
    assert!(detail.contains(SENTINEL), "{detail}");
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
