//! One-time data migrations a product calls from its own migrations (feature `migrations`).
//!
//! [`CanonicalColumns`] brings the usernames and email addresses a product stored before it
//! adopted Forge's parsers to the one form those parsers produce, which the auth APIs compare
//! byte for byte: `aster_forge_validation::username::UsernamePolicy::parse` for usernames and
//! `aster_forge_validation::email::NormalizedEmail::parse` for addresses. It refuses, listing
//! every offending row, while a stored value does not parse or fit its column or two rows of a
//! unique column share a canonical value, and changes nothing then. One call covers every table
//! that holds the same values.

mod canonical;

pub use canonical::{
    CanonicalCollision, CanonicalColumns, CanonicalColumnsError, CanonicalForm, CanonicalTable,
    CanonicalizeOutcome, MysqlColumnProblem, StoredValue, UnparsableValue,
};
