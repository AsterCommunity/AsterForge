//! The digest encoding is a persistent contract: pinned to a known value, and every field and
//! every boundary between fields changes it.

use super::{RequestFields, request_digest};

fn fields() -> RequestFields<'static> {
    RequestFields {
        user_id: 42,
        action: "user.login",
        entity_type: "user",
        entity_id: Some(7),
        entity_name: Some("alice"),
        details: Some(r#"{"ok":true}"#),
        ip_address: Some("192.0.2.1"),
        user_agent: None,
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut hex, byte| {
        write!(hex, "{byte:02x}").expect("write to a String");
        hex
    })
}

/// Stored digests are compared with digests later builds compute: the encoding never changes
/// silently. The value was computed independently of this code, from the documented encoding:
///
/// ```text
/// sha256(b"com.astercosm.forge.audit/log-request/v1"
///        + i64be(42) + u64be(10) + b"user.login" + u64be(4) + b"user"
///        + b"\x01" + i64be(7) + b"\x01" + u64be(5) + b"alice"
///        + b"\x01" + u64be(11) + b'{"ok":true}' + b"\x01" + u64be(9) + b"192.0.2.1"
///        + b"\x00")
/// ```
#[test]
fn the_encoding_is_pinned() {
    assert_eq!(
        hex(&request_digest(&fields())),
        "21b45f7243e23d20b87422a858234b534b86319fe101f2a970c64bbf0ae25c74"
    );
}

/// Each field is covered, and moving bytes from one field to the next, or between an absent and
/// an empty value, gives another digest (the length prefixes and the presence bytes).
#[test]
fn every_field_and_boundary_changes_the_digest() {
    let variants = [
        RequestFields {
            user_id: 43,
            ..fields()
        },
        RequestFields {
            user_id: 0,
            ..fields()
        },
        RequestFields {
            action: "user.logout",
            ..fields()
        },
        RequestFields {
            entity_type: "team",
            ..fields()
        },
        RequestFields {
            entity_id: None,
            ..fields()
        },
        RequestFields {
            entity_id: Some(0),
            ..fields()
        },
        RequestFields {
            entity_id: Some(-7),
            ..fields()
        },
        RequestFields {
            entity_name: None,
            ..fields()
        },
        RequestFields {
            entity_name: Some(""),
            ..fields()
        },
        RequestFields {
            entity_name: Some("Alice"),
            ..fields()
        },
        RequestFields {
            details: None,
            ..fields()
        },
        RequestFields {
            details: Some(r#"{"ok":false}"#),
            ..fields()
        },
        RequestFields {
            ip_address: None,
            ..fields()
        },
        RequestFields {
            ip_address: Some("192.0.2.2"),
            ..fields()
        },
        RequestFields {
            user_agent: Some(""),
            ..fields()
        },
        RequestFields {
            user_agent: Some("agent"),
            ..fields()
        },
        // The same bytes split differently between two fields.
        RequestFields {
            action: "user.loginu",
            entity_type: "ser",
            ..fields()
        },
        // The same value moved to the neighbouring optional field.
        RequestFields {
            ip_address: None,
            user_agent: Some("192.0.2.1"),
            ..fields()
        },
    ];
    let mut seen = vec![request_digest(&fields())];
    for (index, variant) in variants.iter().enumerate() {
        let digest = request_digest(variant);
        assert!(!seen.contains(&digest), "variant {index} collides");
        seen.push(digest);
    }
    assert_ne!(
        request_digest(&RequestFields {
            details: None,
            ..fields()
        }),
        request_digest(&RequestFields {
            details: Some(""),
            ..fields()
        }),
        "absent details are not empty details"
    );
}
