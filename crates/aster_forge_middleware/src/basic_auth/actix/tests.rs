use actix_web::test as actix_test;
use base64::{Engine, prelude::BASE64_STANDARD};

use super::*;

const USER: &str = "prometheus";
const PASSWORD: &str = "pass:with:colons";

fn basic(user: &str, password: &str) -> String {
    format!(
        "Basic {}",
        BASE64_STANDARD.encode(format!("{user}:{password}"))
    )
}

fn headers_with(values: &[&str]) -> HeaderMap {
    let mut request = actix_test::TestRequest::get();
    for value in values {
        request = request.append_header((header::AUTHORIZATION, *value));
    }
    request.to_http_request().headers().clone()
}

fn parse(value: &str) -> Option<(String, String)> {
    BasicCredentials::parse(&headers_with(&[value])).map(|credentials| {
        (
            credentials.username().to_owned(),
            credentials.password().to_owned(),
        )
    })
}

/// The scheme name is case-insensitive (RFC 9110 §11.1); a missing, repeated or other-scheme
/// header is no credentials.
#[test]
fn the_scheme_is_case_insensitive_and_exactly_one_header_counts() {
    let encoded = BASE64_STANDARD.encode("a:b");
    for scheme in ["Basic", "basic", "BASIC", "bAsIc"] {
        assert_eq!(
            parse(&format!("{scheme} {encoded}")),
            Some(("a".to_owned(), "b".to_owned())),
            "{scheme}"
        );
    }
    assert!(parse(&format!("Bearer {encoded}")).is_none());
    assert!(BasicCredentials::parse(&headers_with(&[])).is_none());
    let valid = basic("a", "b");
    assert!(BasicCredentials::parse(&headers_with(&[&valid, &valid])).is_none());
}

#[test]
fn parser_keeps_password_colons_and_accepts_an_empty_pair() {
    assert_eq!(
        parse(&basic(USER, PASSWORD)),
        Some((USER.to_owned(), PASSWORD.to_owned()))
    );
    // Config validation rejects a colon in the username, so every later colon is password.
    assert_eq!(
        parse(&basic("us:er", "pass")),
        Some(("us".to_owned(), "er:pass".to_owned()))
    );
    assert_eq!(parse("Basic Og=="), Some((String::new(), String::new())));
    // Only canonical padded Base64 decodes.
    assert_eq!(
        parse("Basic YTpiYw=="),
        Some(("a".to_owned(), "bc".to_owned()))
    );
    assert!(parse("Basic YTpiYw").is_none());
    // One or more spaces may separate the scheme from the token; other whitespace may not.
    assert_eq!(
        parse("Basic    YTpiYw=="),
        Some(("a".to_owned(), "bc".to_owned()))
    );
    assert!(parse("Basic \tYTpiYw==").is_none());
    assert!(parse("Basic YTpi Yw==").is_none());
    assert!(parse("Basic    ").is_none());
}

#[test]
fn authorization_header_cap_is_inclusive_at_the_limit() {
    let at_limit = format!("Basic {}", "A".repeat(MAX_AUTHORIZATION_HEADER_LEN - 6));
    let over_limit = format!("{at_limit}A");
    assert_eq!(at_limit.len(), MAX_AUTHORIZATION_HEADER_LEN);
    assert!(single_bounded_authorization(&headers_with(&[&at_limit])).is_some());
    assert!(single_bounded_authorization(&headers_with(&[&over_limit])).is_none());
    // The largest credential the field caps allow still fits well inside the header cap.
    let largest = basic(&"u".repeat(MAX_USERNAME_LEN), &"p".repeat(MAX_PASSWORD_LEN));
    assert!(largest.len() < MAX_AUTHORIZATION_HEADER_LEN);
    assert!(parse(&largest).is_some());
}

#[test]
fn field_caps_are_inclusive_and_count_bytes() {
    let user_at = "u".repeat(MAX_USERNAME_LEN);
    let password_at = "p".repeat(MAX_PASSWORD_LEN);
    assert!(parse(&basic(&user_at, "x")).is_some());
    assert!(parse(&basic(&format!("{user_at}u"), "x")).is_none());
    assert!(parse(&basic("u", &password_at)).is_some());
    assert!(parse(&basic("u", &format!("{password_at}p"))).is_none());
    // 86 three-byte characters are 258 bytes: over the cap although only 86 characters.
    assert!(parse(&basic(&"猫".repeat(86), "x")).is_none());
    assert!(parse(&basic(&"猫".repeat(85), "x")).is_some());
    assert!(parse(&basic("u", &"猫".repeat(MAX_PASSWORD_LEN / 3 + 1))).is_none());
}

#[test]
fn control_characters_in_either_field_are_rejected() {
    for control in [
        '\0', '\t', '\n', '\r', '\u{1b}', '\u{7f}', '\u{85}', '\u{9f}',
    ] {
        assert!(
            parse(&basic(&format!("pro{control}metheus"), PASSWORD)).is_none(),
            "username with {control:?}"
        );
        assert!(
            parse(&basic(USER, &format!("pass{control}word"))).is_none(),
            "password with {control:?}"
        );
    }
    // Non-control Unicode is ordinary credential text.
    assert!(parse(&basic("普罗米修斯", "密码 with spaces")).is_some());
}

#[test]
fn realm_must_fit_an_unescaped_quoted_string() {
    // A `const` refuses these at compile time (the `compile_fail` doctest on `BasicRealm`);
    // evaluated at run time, the same check panics.
    for realm in [
        "",
        "quote\"realm",
        "back\\slash",
        "line\nbreak",
        "tab\there",
        "nul\0byte",
        "unit\u{1f}separator",
        "del\u{7f}",
        "猫 WebDAV",
        "caf\u{e9}",
    ] {
        assert!(
            std::panic::catch_unwind(|| BasicRealm::new(realm)).is_err(),
            "{realm:?}"
        );
    }
    // The printable ASCII bounds and every punctuation mark but `"` and `\` are accepted.
    for realm in [
        " ",
        "~",
        " ~!#$%&'()*+,-./:;<=>?@[]^_`{|}",
        "AsterDrive WebDAV",
    ] {
        assert_eq!(BasicRealm::new(realm).as_str(), realm);
    }
}

/// The challenge names the realm and asks for UTF-8 (RFC 7617 §2.1); `Debug` hides credentials.
#[test]
fn the_challenge_carries_the_realm_and_utf8_and_debug_hides_credentials() {
    assert_eq!(
        basic_challenge(BasicRealm::new("AsterDrive WebDAV")),
        "Basic realm=\"AsterDrive WebDAV\", charset=\"UTF-8\""
    );
    assert_eq!(
        basic_challenge(BasicRealm::new(" ~!#$%&'()*+,-./:;<=>?@[]^_`{|}")),
        "Basic realm=\" ~!#$%&'()*+,-./:;<=>?@[]^_`{|}\", charset=\"UTF-8\""
    );
    let credentials = BasicCredentials::parse(&headers_with(&[&basic(USER, PASSWORD)])).unwrap();
    let debug = format!("{credentials:?}");
    assert!(
        !debug.contains(USER) && !debug.contains(PASSWORD),
        "{debug}"
    );
}
