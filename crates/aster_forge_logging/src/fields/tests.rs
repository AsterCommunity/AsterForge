//! The vocabulary tables and the const checks the macros run over them.

use super::{ALIASES, CLASSIFICATIONS, DENIED, REFUSED_DURATION_SUFFIXES};
use crate::__private::{
    alias_refusal, debug_is_allowed, duration_unit_is_allowed, is_listed, name_is_allowed,
};

/// A module of a crate no `PENDING` entry names: every check applies.
const CHECKED: &str = "aster_service::jobs";

fn canonical(alias: &str) -> Option<&'static str> {
    ALIASES
        .iter()
        .find(|entry| entry.name() == alias)
        .map(super::Alias::canonical)
}

/// The aliases 47 named for #294 map to their canonical fields (decision 4).
#[test]
fn aliases_map_to_their_canonical_names() {
    for (alias, expected) in [
        ("kind", "task_kind"),
        ("attempt_count", "attempt"),
        ("count", "<plural noun>"),
        ("due_count", "due"),
        ("user_id", "account_id"),
        ("target", "endpoint_host"),
        ("smtp_host", "endpoint_host"),
        ("duration", "elapsed_ms"),
        ("configured_backend", "backend"),
        ("active_backend", "backend"),
    ] {
        assert_eq!(canonical(alias), Some(expected), "{alias}");
    }
}

/// The tables are disjoint and consistent: an alias is neither denied nor itself canonical, and
/// no name is listed twice.
#[test]
fn the_tables_are_consistent() {
    for entry in ALIASES {
        assert!(!DENIED.contains(&entry.name()), "{}", entry.name());
        assert!(
            canonical(entry.canonical()).is_none(),
            "{} maps to the alias {}",
            entry.name(),
            entry.canonical()
        );
        assert!(name_is_allowed(entry.canonical()), "{}", entry.canonical());
        assert_eq!(
            ALIASES
                .iter()
                .filter(|other| other.name() == entry.name())
                .count(),
            1,
            "{}",
            entry.name()
        );
    }
    for name in DENIED.iter().chain(CLASSIFICATIONS) {
        let list = if DENIED.contains(name) {
            DENIED
        } else {
            CLASSIFICATIONS
        };
        assert_eq!(
            list.iter().filter(|other| *other == name).count(),
            1,
            "{name}"
        );
    }
    for name in CLASSIFICATIONS {
        assert!(name_is_allowed(name), "{name}");
        assert!(canonical(name).is_none(), "{name}");
    }
}

/// The refusal names the alias and its replacement, so the compile error says what to write.
#[test]
fn an_alias_refusal_names_the_canonical_field() {
    assert_eq!(
        alias_refusal(CHECKED, "kind"),
        "field `kind` is an alias (aster_forge_logging::fields::ALIASES): name it `task_kind`"
    );
    assert_eq!(
        alias_refusal(CHECKED, "r#user_id"),
        "field `user_id` is an alias (aster_forge_logging::fields::ALIASES): name it `account_id`"
    );
    for allowed in [
        "task_kind",
        "kinds",
        "provider_kind",
        "account_id",
        "counted",
        "r#",
    ] {
        assert_eq!(alias_refusal(CHECKED, allowed), "", "{allowed}");
    }
}

/// `_secs` and `_seconds` are refused as suffixes only; `_ms` and words containing them pass.
#[test]
fn duration_suffixes_are_refused() {
    assert_eq!(REFUSED_DURATION_SUFFIXES, ["_secs", "_seconds"]);
    for refused in ["ttl_secs", "elapsed_seconds", "r#grace_secs", "_secs"] {
        assert!(!duration_unit_is_allowed(CHECKED, refused), "{refused}");
    }
    for allowed in [
        "ttl_ms",
        "secs",
        "seconds",
        "secs_left",
        "elapsed_seconds_x",
        "r#",
    ] {
        assert!(duration_unit_is_allowed(CHECKED, allowed), "{allowed}");
    }
}

/// `?` is refused on classifications only, raw identifiers included.
#[test]
fn debug_is_refused_on_classifications() {
    for refused in [
        "outcome",
        "reason",
        "decision",
        "error_kind",
        "r#backend",
        "lane",
    ] {
        assert!(!debug_is_allowed(CHECKED, refused), "{refused}");
    }
    for allowed in ["detail", "outcomes", "task_kind", "template_code"] {
        assert!(debug_is_allowed(CHECKED, allowed), "{allowed}");
    }
}

/// An exemption is keyed by crate and name: the crate before the first `::` must match exactly,
/// so a crate whose name extends an exempt one is checked.
#[test]
fn exemptions_match_the_crate_and_name_exactly() {
    let list = [("aster_forge_db", "elapsed_seconds")];
    for exempt in [
        "aster_forge_db",
        "aster_forge_db::transaction",
        "aster_forge_db::a::b",
    ] {
        assert!(is_listed(&list, exempt, b"elapsed_seconds"), "{exempt}");
    }
    for checked in [
        "aster_forge_db_migration::forge",
        "aster_forge_d",
        "aster_forge_tasks::aster_forge_db",
        "",
    ] {
        assert!(!is_listed(&list, checked, b"elapsed_seconds"), "{checked}");
    }
    assert!(!is_listed(&list, "aster_forge_db", b"phase_seconds"));
}

/// Every exempt entry still names a field its crate would otherwise be refused, so a stale
/// entry cannot hide a new alias.
#[test]
fn every_pending_entry_is_a_violation() {
    for &(krate, name) in super::PENDING {
        let refused = !alias_refusal(CHECKED, name).is_empty()
            || !duration_unit_is_allowed(CHECKED, name)
            || !debug_is_allowed(CHECKED, name);
        assert!(refused, "{krate}: {name} is no violation; delete the entry");
        assert!(
            name_is_allowed(name),
            "{krate}: {name} is denied; exemptions skip no denial"
        );
    }
}
