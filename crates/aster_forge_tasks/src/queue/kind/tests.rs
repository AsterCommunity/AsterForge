use super::{TaskKindName, TaskLaneName, is_wire_name};

#[test]
fn wire_names_follow_the_rule() {
    for name in ["a", "texture_preview_generate", "archive2", &"a".repeat(64)] {
        assert!(is_wire_name(name), "{name}");
    }
    for name in ["", "A", "_a", "1a", "a-b", "a b", "aé", &"a".repeat(65)] {
        assert!(!is_wire_name(name), "{name}");
    }
}

#[test]
fn names_keep_their_wire_value() {
    const KIND: TaskKindName = TaskKindName::new("archive_compress");
    const LANE: TaskLaneName = TaskLaneName::new("archive");
    assert_eq!(KIND.as_str(), "archive_compress");
    assert_eq!(LANE.as_str(), "archive");
}

/// Whether `name` makes a kind (`TaskKindName::new` panics otherwise, at compile time for a
/// constant).
fn makes_a_kind(name: &str) -> bool {
    let name: &'static str = Box::leak(name.to_owned().into_boxed_str());
    std::panic::catch_unwind(|| TaskKindName::new(name)).is_ok()
}

#[test]
fn kind_names_may_be_reverse_dns() {
    const KIND: TaskKindName = TaskKindName::new("com.astercosm.forge.auth.account_purge");
    assert_eq!(KIND.as_str(), "com.astercosm.forge.auth.account_purge");
    for name in [
        "a",
        "texture_preview_generate",
        "com.astercosm.forge.auth.account_purge",
        "a.b2.c_d",
        &"a".repeat(64),
    ] {
        assert!(makes_a_kind(name), "{name}");
    }
    let long = format!("com.{}", "a".repeat(61));
    for name in [
        "", ".", "a.", ".a", "a..b", "a.1b", "a._b", "A.b", "a b", "aé", &long,
    ] {
        assert!(!makes_a_kind(name), "{name}");
    }
}
