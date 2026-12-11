#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::EscapedChain;
use crate::test_support::CapturedLogs;

#[derive(Debug, thiserror::Error)]
#[error("deliver failed\nERROR aster_forge_mail: forged record")]
struct Outer(#[source] Middle);

#[derive(Debug, thiserror::Error)]
#[error("render \u{1b}[31mred\u{1b}[0m")]
struct Middle(#[source] Inner);

#[derive(Debug, thiserror::Error)]
#[error("smtp\r\nsaid no")]
struct Inner;

#[test]
fn every_link_is_escaped_and_joined_outermost_first() {
    let error = Outer(Middle(Inner));
    assert_eq!(
        format!("{:?}", EscapedChain::new(&error)),
        r#""deliver failed\nERROR aster_forge_mail: forged record": "render \u{1b}[31mred\u{1b}[0m": "smtp\r\nsaid no""#
    );
}

#[test]
fn a_single_error_is_one_literal() {
    assert_eq!(
        format!("{:?}", EscapedChain::new(&Inner)),
        r#""smtp\r\nsaid no""#
    );
}

/// As a field, the chain holds no raw line break or escape byte, so the record stays one line,
/// and every link of the chain is in it.
#[test]
fn a_newline_or_ansi_payload_cannot_forge_a_record() {
    let logs = CapturedLogs::new();
    let error = Outer(Middle(Inner));
    logs.capture(|| crate::warn!(error = ?EscapedChain::new(&error), "callback failed"));

    let events = logs.events();
    assert_eq!(events.len(), 1);
    let rendered = events[0].field("error").expect("the error field");
    for raw in ['\n', '\r', '\u{1b}'] {
        assert!(!rendered.contains(raw), "{raw:?} in {rendered}");
    }
    for link in [
        r"deliver failed\nERROR aster_forge_mail: forged record",
        r"render \u{1b}[31mred\u{1b}[0m",
        r"smtp\r\nsaid no",
    ] {
        assert!(rendered.contains(link), "{link} missing from {rendered}");
    }
    assert_eq!(logs.text().lines().count(), 1);
}
