//! Forge call sites that still break the vocabulary, exempt until their crate is migrated (#294).
//!
//! Each entry is `(crate, field name)`: the macros skip the alias, duration-suffix and `?` checks
//! for that name in that crate only; the denylist has no exemptions. Every other crate, product
//! code included, is checked now.
//!
//! The list only shrinks. A crate's migration PR renames its fields and deletes its entries in the
//! same change; never add one. The PR that deletes the last entry also deletes this module and
//! `PENDING`'s use in `__private`, which leaves the checks unconditional.
pub(crate) const PENDING: &[(&str, &str)] = &[
];
