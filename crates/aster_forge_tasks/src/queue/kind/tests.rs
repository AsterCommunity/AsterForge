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
