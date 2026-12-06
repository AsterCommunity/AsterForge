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
    ("aster_forge_auth", "backoff_seconds"),
    ("aster_forge_cache", "active_backend"),
    ("aster_forge_cache", "configured_backend"),
    ("aster_forge_cache", "cooldown_secs"),
    ("aster_forge_cache", "target"),
    ("aster_forge_cache", "ttl_secs"),
    ("aster_forge_config", "count"),
    ("aster_forge_db", "backend"),
    ("aster_forge_db", "elapsed_seconds"),
    ("aster_forge_db", "outcome"),
    ("aster_forge_db", "phase_seconds"),
    ("aster_forge_mail", "attempt_count"),
    ("aster_forge_mail", "due_count"),
    ("aster_forge_mail", "retry_delay_secs"),
    ("aster_forge_mail", "smtp_host"),
    ("aster_forge_mail", "stale_secs"),
    ("aster_forge_mail", "timeout_secs"),
    ("aster_forge_middleware", "user_id"),
    ("aster_forge_runtime", "duration"),
    ("aster_forge_tasks", "attempt_count"),
    ("aster_forge_tasks", "elapsed_seconds"),
    ("aster_forge_tasks", "grace_secs"),
    ("aster_forge_tasks", "kind"),
    ("aster_forge_tasks", "lane"),
    ("aster_forge_tasks", "poll_delay_seconds"),
    ("aster_forge_tasks", "queue_delay_seconds"),
];
