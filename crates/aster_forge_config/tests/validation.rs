//! Compile-time and runtime checks for the configuration validation contract.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::cell::Cell;
use std::error::Error as _;

use aster_forge_config::{ConfigCoreError, ValidatableConfig, ValidateConfig};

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

/// No cross-section rules: its `validate()` is its sections alone.
#[derive(Debug, ValidateConfig)]
struct GenericConfig<T> {
    section: T,
}

#[test]
fn derive_validates_every_named_section() {
    let config = TestConfig {
        valid: ValidSection,
        invalid: InvalidSection,
    };
    let error = config.validate().unwrap_err();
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

/// A root whose cross-section rule refuses once its sections pass, and counts its runs.
#[derive(ValidateConfig)]
#[validate_config(cross_section = Guarded::cross_section)]
struct Guarded<S> {
    section: S,
    cross_section_runs: Runs,
}

/// How many times a root's cross-section rule ran; a section with no rules of its own.
#[derive(Default)]
struct Runs(Cell<u32>);

impl ValidatableConfig for Runs {
    fn validate(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

impl<S> Guarded<S> {
    fn new(section: S) -> Self {
        Self {
            section,
            cross_section_runs: Runs::default(),
        }
    }

    fn cross_section(&self) -> aster_forge_config::Result<()> {
        self.cross_section_runs
            .0
            .set(self.cross_section_runs.0.get() + 1);
        Err(ConfigCoreError::invalid_section(
            "root",
            Refused("cross-section"),
        ))
    }
}

/// A configuration value built in memory (a CLI override, a test) gets every section's rules
/// through its root's `validate()`, the one way to validate (#102).
#[test]
fn root_validate_catches_a_section_error() {
    let built = TestConfig {
        valid: ValidSection,
        invalid: InvalidSection,
    };
    let error = built.validate().unwrap_err();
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
}

/// The cross-section rules run once, after every section passed, and not at all when a section
/// refused.
#[test]
fn cross_section_rules_run_after_the_sections() {
    let passing = Guarded::new(ValidSection);
    let error = passing.validate().unwrap_err();
    assert!(
        matches!(
            error,
            ConfigCoreError::InvalidSection {
                section: "root",
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(passing.cross_section_runs.0.get(), 1);

    let refused = Guarded::new(InvalidSection);
    let error = refused.validate().unwrap_err();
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
    assert_eq!(
        refused.cross_section_runs.0.get(),
        0,
        "the section refused first"
    );
}

/// Without `#[validate_config(cross_section = ..)]` a root has no rules beyond its sections.
#[test]
fn a_root_without_cross_section_rules_is_its_sections() {
    assert!(
        GenericConfig {
            section: ValidSection
        }
        .validate()
        .is_ok()
    );
    assert!(
        GenericConfig {
            section: InvalidSection
        }
        .validate()
        .is_err()
    );
}

/// A derived struct inside a derived root validates its own fields: the derive recurses.
#[test]
fn nested_derived_sections_are_validated() {
    #[derive(ValidateConfig)]
    struct Outer {
        valid: ValidSection,
        inner: TestConfig,
    }
    let error = Outer {
        valid: ValidSection,
        inner: TestConfig {
            valid: ValidSection,
            invalid: InvalidSection,
        },
    }
    .validate()
    .unwrap_err();
    assert_eq!(error.to_string(), "invalid test configuration");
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
    assert!(config.validate().is_ok());
}

#[test]
fn loader_propagates_root_rules_after_successful_sections() {
    #[derive(Debug, ValidateConfig)]
    #[validate_config(cross_section = refuse)]
    struct Root {
        section: ValidSection,
    }
    fn refuse(_: &Root) -> aster_forge_config::Result<()> {
        Err(ConfigCoreError::invalid_section(
            "root",
            Refused("cross-section rule"),
        ))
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
