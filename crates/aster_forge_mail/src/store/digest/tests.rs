//! The digest encoding is a persistent contract: pinned to a known value, and every field and
//! every boundary between fields changes it.

use chrono::{DateTime, Duration, TimeZone, Utc};

use super::{RequestFields, request_digest};

fn at() -> DateTime<Utc> {
    Utc.timestamp_opt(1_780_000_000, 123_456_000)
        .single()
        .expect("timestamp")
}

fn fields() -> RequestFields<'static> {
    RequestFields {
        template_code: "password_reset",
        to_address: "user@example.com",
        to_name: Some("User"),
        payload_json: r#"{"code":"123456"}"#,
        next_attempt_at: at(),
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
/// sha256(b"com.astercosm.forge.mail/outbox-request/v1"
///        + u64be(14) + b"password_reset" + u64be(16) + b"user@example.com"
///        + b"\x01" + u64be(4) + b"User" + u64be(17) + b'{"code":"123456"}'
///        + i64be(1_780_000_000_123_456))
/// ```
#[test]
fn the_encoding_is_pinned() {
    assert_eq!(
        hex(&request_digest(&fields())),
        "55d32246ec7f9eb78683e635bc93191d0f3985522746fda17105ee5827532807"
    );
}

/// Each field is covered, and moving bytes from one field to the next, or between an absent and
/// an empty name, gives another digest (the length prefixes and the presence byte).
#[test]
fn every_field_and_boundary_changes_the_digest() {
    let base = request_digest(&fields());
    let variants = [
        RequestFields {
            template_code: "password_resets",
            ..fields()
        },
        RequestFields {
            to_address: "user@example.org",
            ..fields()
        },
        RequestFields {
            to_name: None,
            ..fields()
        },
        RequestFields {
            to_name: Some(""),
            ..fields()
        },
        RequestFields {
            to_name: Some("user"),
            ..fields()
        },
        RequestFields {
            payload_json: r#"{"code":"123457"}"#,
            ..fields()
        },
        RequestFields {
            next_attempt_at: at() + Duration::microseconds(1),
            ..fields()
        },
        // The same bytes split differently between two fields.
        RequestFields {
            template_code: "password_resetu",
            to_address: "ser@example.com",
            ..fields()
        },
    ];
    let mut seen = vec![base];
    for variant in variants {
        let digest = request_digest(&variant);
        assert!(!seen.contains(&digest), "a collision");
        seen.push(digest);
    }
    assert_ne!(
        request_digest(&RequestFields {
            to_name: None,
            ..fields()
        }),
        request_digest(&RequestFields {
            to_name: Some(""),
            ..fields()
        }),
        "an absent name is not an empty one"
    );
}

/// `next_attempt_at` counts at the precision every backend stores: digits below a microsecond
/// don't change the digest, one microsecond does.
#[test]
fn next_attempt_at_counts_in_microseconds() {
    let base = request_digest(&fields());
    assert_eq!(
        request_digest(&RequestFields {
            next_attempt_at: at() + Duration::nanoseconds(999),
            ..fields()
        }),
        base
    );
    assert_ne!(
        request_digest(&RequestFields {
            next_attempt_at: at() - Duration::nanoseconds(1),
            ..fields()
        }),
        base
    );
}
