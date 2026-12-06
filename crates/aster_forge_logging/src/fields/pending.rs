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
    ("aster_forge_db", "backend"),
    ("aster_forge_db", "elapsed_seconds"),
    ("aster_forge_db", "outcome"),
    ("aster_forge_db", "phase_seconds"),
    ("aster_forge_runtime", "duration"),
    ("aster_forge_tasks", "attempt_count"),
    ("aster_forge_tasks", "elapsed_seconds"),
    ("aster_forge_tasks", "grace_secs"),
    ("aster_forge_tasks", "kind"),
    ("aster_forge_tasks", "lane"),
    ("aster_forge_tasks", "poll_delay_seconds"),
    ("aster_forge_tasks", "queue_delay_seconds"),
];
