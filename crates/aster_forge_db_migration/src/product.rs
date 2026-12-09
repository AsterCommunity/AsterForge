//! Helpers for a product's own migrations: column builders (`columns`), indexes (`index`),
//! full-text search (`search`), byte-exact string columns (`byte_exact`), the name key columns
//! (`name_key`, feature `name-key`), the identifier check they share (`plain_identifier`) and
//! the report a refusal writes (`refusal_report`).

pub(super) mod byte_exact;
pub(super) mod columns;
pub(super) mod index;
#[cfg(feature = "name-key")]
pub(super) mod name_key;
pub(super) mod plain_identifier;
pub(super) mod refusal_report;
pub(super) mod search;
