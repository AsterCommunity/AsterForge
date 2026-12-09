//! The product's `config.toml` file: its one write path (`write`), the declared migrations of its
//! keys (`migrations`, feature `config-migrations`), the secrets generated into it
//! (`generated_secrets`, feature `generated-secrets`), which keys the environment sets
//! ([`environment`]), and the `ValidatableConfig` implementations of the Forge sections a product
//! embeds (`database` with feature `db`, and `logging`).

#[cfg(any(feature = "generated-secrets", feature = "config-migrations"))]
pub mod write;
#[cfg(feature = "config-migrations")]
pub mod migrations;
pub mod environment;
#[cfg(feature = "generated-secrets")]
pub mod generated_secrets;
mod sections;
