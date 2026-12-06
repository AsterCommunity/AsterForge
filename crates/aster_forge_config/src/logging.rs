//! `ValidatableConfig` for `aster_forge_logging::LoggingConfig` (feature `logging`, #295).
//!
//! A product's root config embeds `aster_forge_logging::LoggingConfig` as its `[logging]` section;
//! `load_config` then runs the logging crate's own rules ([`LoggingConfig::validate`]: at least one
//! output, each compiled in and not duplicated, file paths ending in a file name, retention only
//! with rotation, module-path targets), so a bad section fails at load, before logging starts.
//! The level and format are enums, so serde refuses an unknown one while parsing. The rules live
//! only in `aster_forge_logging`. A refusal is [`ConfigCoreError::InvalidSection`] for the
//! section `logging`, with the logging crate's `LoggingConfigError` as its source.
//!
//! ```
//! #[derive(serde::Deserialize, aster_forge_config::ValidateConfig)]
//! struct Root {
//!     #[serde(default)]
//!     logging: aster_forge_logging::LoggingConfig,
//! }
//!
//! impl aster_forge_config::ValidatableConfig for Root {
//!     fn validate(&self) -> aster_forge_config::Result<()> {
//!         Ok(())
//!     }
//! }
//!
//! let root: Root = aster_forge_config::load_config(|| {
//!     serde_json::from_str(r#"{"logging": {"level": "debug", "targets": {"sqlx": "warn"}}}"#)
//! })?;
//! assert_eq!(root.logging.level, aster_forge_logging::LevelFilter::Debug);
//!
//! // No output is refused at load.
//! let silent = aster_forge_config::load_config(|| {
//!     serde_json::from_str::<Root>(r#"{"logging": {"outputs": []}}"#)
//! });
//! assert!(matches!(
//!     silent,
//!     Err(aster_forge_config::ConfigCoreError::InvalidSection { section: "logging", .. })
//! ));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use aster_forge_logging::LoggingConfig;

use crate::{ConfigCoreError, Result, ValidatableConfig};

impl ValidatableConfig for LoggingConfig {
    fn validate(&self) -> Result<()> {
        LoggingConfig::validate(self)
            .map_err(|error| ConfigCoreError::invalid_section("logging", error))
    }
}

#[cfg(test)]
mod tests;
