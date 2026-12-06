//! `ValidatableConfig` for `aster_forge_db::DatabaseConfigInput` (feature `db`, #197).
//!
//! A product's root config embeds `aster_forge_db::DatabaseConfigInput` as its `[database]`
//! section; `load_config` then runs the database crate's own rules on what the section states
//! ([`DatabaseConfigInput::validate`]: a given URL is not empty and its credentials combine with
//! the base URL, `pool_size` is at least 1), so a bad section fails at load, before any
//! connection attempt. A missing URL passes here: the product's default fills it in
//! [`DatabaseConfigInput::resolve`], which validates the resolved config as a whole. The rules
//! live only in `aster_forge_db`. A refusal is [`ConfigCoreError::InvalidSection`] for the section
//! `database`, with the database crate's error (`aster_forge_db::DbError`) as its source.
//!
//! The input is the side validated at load because it is what the root config holds and what
//! `load_config` sees; the resolved `DatabaseConfig` exists only after `resolve`, which already
//! validates it.
//!
//! ```
//! #[derive(serde::Deserialize, aster_forge_config::ValidateConfig)]
//! struct Root {
//!     #[serde(default)]
//!     database: aster_forge_db::DatabaseConfigInput,
//! }
//!
//! impl aster_forge_config::ValidatableConfig for Root {
//!     fn validate(&self) -> aster_forge_config::Result<()> {
//!         Ok(())
//!     }
//! }
//!
//! let root: Root =
//!     aster_forge_config::load_config(|| serde_json::from_str(r#"{"database": {"pool_size": 20}}"#))?;
//! let database = root.database.resolve("sqlite://data/product.db?mode=rwc")?;
//! assert_eq!(database.pool_size, 20);
//!
//! // A zero pool is refused at load.
//! let zero = aster_forge_config::load_config(|| {
//!     serde_json::from_str::<Root>(r#"{"database": {"pool_size": 0}}"#)
//! });
//! assert!(matches!(
//!     zero,
//!     Err(aster_forge_config::ConfigCoreError::InvalidSection { section: "database", .. })
//! ));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use aster_forge_db::DatabaseConfigInput;

use crate::{ConfigCoreError, Result, ValidatableConfig};

impl ValidatableConfig for DatabaseConfigInput {
    fn validate(&self) -> Result<()> {
        DatabaseConfigInput::validate(self)
            .map_err(|error| ConfigCoreError::invalid_section("database", error))
    }
}

#[cfg(test)]
mod tests;
