//! The supersede key encoding is a persistent contract: pinned to a known value; spellings of one
//! address share a key, and every other purpose or recipient gets another.

use super::supersede_key;
use crate::{MailOutboxFieldProblem, MailTemplateCode};

const RESET: MailTemplateCode = MailTemplateCode::new("password_reset");

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut hex, byte| {
        write!(hex, "{byte:02x}").expect("write to a String");
        hex
    })
}

fn key(template_code: &MailTemplateCode, to_address: &str) -> [u8; 32] {
    supersede_key(template_code, to_address).expect("a valid address")
}

/// Stored keys are compared with keys later builds compute: the encoding never changes silently.
/// The value was computed independently of this code, from the documented encoding:
///
/// ```text
/// sha256(b"com.astercosm.forge.mail/outbox-supersede/v1"
///        + u64be(14) + b"password_reset" + u64be(16) + b"user@example.com")
/// ```
#[test]
fn the_encoding_is_pinned() {
    assert_eq!(
        hex(&key(&RESET, "user@example.com")),
        "5c3c4fe7df6a2f971cba68cae8517129adb5a3f2763e18e84ea5cebce56d9ab0"
    );
}

/// The key covers the normalized address: case, surrounding space, a fullwidth or punycode
/// domain and a decomposed local part are one recipient.
#[test]
fn spellings_of_one_address_share_a_key() {
    let base = key(&RESET, "josé@bücher.example");
    for spelling in [
        "JOSé@BÜCHER.EXAMPLE",
        "  josé@bücher.example ",
        "jose\u{301}@bücher.example",
        "josé@xn--bcher-kva.example",
        "josé@ｂücher.example",
    ] {
        assert_eq!(key(&RESET, spelling), base, "{spelling:?}");
    }
}

/// Another purpose, another recipient, or bytes moved across the field boundary is another key;
/// a non-ASCII local part keeps its case, as `NormalizedEmail` does.
#[test]
fn another_purpose_or_recipient_is_another_key() {
    let base = key(&RESET, "user@example.com");
    let others = [
        key(&MailTemplateCode::new("email_change"), "user@example.com"),
        key(&RESET, "user+1@example.com"),
        key(&RESET, "user@example.org"),
        key(&MailTemplateCode::new("password_rese"), "tuser@example.com"),
    ];
    for (index, other) in others.iter().enumerate() {
        assert_ne!(*other, base, "variant {index}");
    }
    assert_ne!(key(&RESET, "é@x.example"), key(&RESET, "É@x.example"));
}

/// An address that does not normalize is refused, and the problem does not carry it.
#[test]
fn an_address_that_does_not_normalize_is_refused() {
    for address in [
        "not-an-address",
        "user@",
        "us\u{200d}er@example.com",
        "ｕser@example.com",
    ] {
        assert_eq!(
            supersede_key(&RESET, address),
            Err(MailOutboxFieldProblem::NotAnEmailAddress),
            "{address:?}"
        );
    }
}
