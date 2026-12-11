#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::CacheGroup;

#[test]
fn levels_are_the_prefixes_of_the_path() {
    let group = CacheGroup::new("root").child("a").child(7);
    assert_eq!(group.depth(), 3);
    let levels: Vec<&[u8]> = group.levels().collect();
    assert_eq!(levels.len(), 3);
    assert_eq!(levels[0], CacheGroup::new("root").own_level());
    assert_eq!(levels[1], CacheGroup::new("root").child("a").own_level());
    assert_eq!(levels[2], group.own_level());
    assert!(group.entry("leaf").starts_with(group.own_level()));
}

/// Length prefixes keep every path distinct, whatever the segments contain.
#[test]
fn different_paths_never_encode_alike() {
    let cases = [
        CacheGroup::new("a").child("b:c"),
        CacheGroup::new("a").child("b").child("c"),
        CacheGroup::new("a:b").child("c"),
        CacheGroup::new("a").child(""),
        CacheGroup::new("a").child("").child(""),
        CacheGroup::new("a"),
    ];
    for (i, left) in cases.iter().enumerate() {
        for (j, right) in cases.iter().enumerate() {
            assert_eq!(i == j, left.own_level() == right.own_level(), "{i} {j}");
            assert_eq!(i == j, left == right, "{i} {j}");
        }
    }
    // Entries of different groups never encode alike. (An entry may encode like a group level:
    // entries and generations are separate namespaces on both backends.)
    let group = CacheGroup::new("a");
    assert_ne!(group.entry("bc"), group.child("b").entry("c"));
    assert_ne!(group.entry(""), group.child("").entry(""));
}

#[test]
fn children_display_their_segment() {
    assert_eq!(
        CacheGroup::new("team").child(42),
        CacheGroup::new("team").child("42")
    );
}

/// Debug shows the code-chosen root and the depth, never a child segment.
#[test]
fn debug_hides_child_segments() {
    let shown = format!(
        "{:?}",
        CacheGroup::new("webdav_auth").child("alice@example.com")
    );
    assert_eq!(shown, r#"CacheGroup { root: "webdav_auth", depth: 2, .. }"#);
    let lookup = super::GroupLookup::uncached();
    assert_eq!(format!("{:?}", lookup.fill), r#"GroupFill("detached")"#);
}
