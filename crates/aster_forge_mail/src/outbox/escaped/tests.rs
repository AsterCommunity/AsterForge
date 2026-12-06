use super::EscapedChain;

#[derive(Debug, thiserror::Error)]
#[error("deliver failed\nforged")]
struct Outer(#[source] Inner);

#[derive(Debug, thiserror::Error)]
#[error("smtp \u{1b}[31mred")]
struct Inner;

#[test]
fn every_link_is_escaped_and_joined() {
    let error = Outer(Inner);
    assert_eq!(
        format!("{:?}", EscapedChain(&error)),
        r#""deliver failed\nforged": "smtp \u{1b}[31mred""#
    );
}

#[test]
fn a_single_error_is_one_literal() {
    assert_eq!(
        format!("{:?}", EscapedChain(&Inner)),
        r#""smtp \u{1b}[31mred""#
    );
}
