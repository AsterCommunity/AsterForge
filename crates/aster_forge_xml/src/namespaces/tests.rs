//! The numbers that stand for namespace names. Attribute names are compared by them alone, so a
//! wrong number is a missed or an invented duplicate.

use super::{NamespaceId, NamespaceTable, has_duplicate_name};
use crate::XmlSafetyError;

fn id(table: &NamespaceTable, prefix: &str) -> NamespaceId {
    table.lookup(prefix).expect("bound prefix").0
}

#[test]
fn bindings_in_scope_share_a_number_exactly_when_they_share_a_name() {
    let mut table = NamespaceTable::new(8);
    table.declare("a", "urn:1").expect("a");
    table.declare("b", "urn:2").expect("b");
    let outer = table.len();
    table.declare("c", "urn:1").expect("c");
    table.declare("", "urn:2").expect("default");
    // `b` is rebound here, and its outer name keeps its number.
    table.declare("b", "urn:3").expect("inner b");
    assert_eq!(id(&table, "a"), id(&table, "c"));
    assert_ne!(id(&table, "a"), id(&table, ""));
    let (default, inner) = (id(&table, ""), id(&table, "b"));
    assert_ne!(default, inner);
    table.close(outer);
    assert_eq!(id(&table, "b"), default);
    // A closed number is not given to another name.
    table.declare("d", "urn:4").expect("d");
    assert_ne!(id(&table, "d"), inner);
    for reserved in [NamespaceId::NONE, NamespaceId::XML, NamespaceId::XMLNS] {
        assert_ne!(id(&table, "a"), reserved);
    }
    assert_eq!(id(&table, "xml"), NamespaceId::XML);
}

#[test]
fn lookups_find_the_innermost_binding() {
    let mut table = NamespaceTable::new(3);
    assert!(table.lookup("").is_none());
    assert!(table.lookup("xmlns").is_none());
    table.declare("", "urn:1").expect("default");
    table.declare("", "").expect("undeclared default");
    assert!(table.lookup("").is_none());
    table.declare("p", "urn:1").expect("p");
    assert_eq!(table.lookup("p").map(|(_, name)| name), Some("urn:1"));
    assert!(table.lookup("pp").is_none());
    assert_eq!(
        table.declare("q", "urn:1"),
        Err(XmlSafetyError::TooManyNamespaces)
    );
}

#[test]
fn duplicate_names_have_the_same_number_and_local_name() {
    let (first, second) = (NamespaceId(3), NamespaceId(4));
    assert!(!has_duplicate_name(&mut [
        (first, "a"),
        (second, "a"),
        (first, "b")
    ]));
    assert!(has_duplicate_name(&mut [
        (first, "a"),
        (second, "a"),
        (first, "a")
    ]));
}
