use aster_forge_validation::identity::username::UsernamePolicy;

use super::sealed::Sealed;
use super::*;

const WEBDAV: ReverseDns = ReverseDns::new("com.example.drive.webdav");

fn exact(value: &str) -> ExactIdentifier {
    ExactIdentifier::new(WEBDAV, value).unwrap()
}

/// Values are kept byte for byte: what a username or email parser would split, trim, fold or
/// normalize stays as given, and distinct spellings stay distinct.
#[test]
fn values_are_kept_exactly_as_given() {
    for value in [
        "My.Dav",
        "dav@host",
        "a.b@c.d",
        " padded ",
        " ",
        "\u{C9}t\u{E9}",
        "E\u{301}te\u{301}",
        "\u{FF41}lice",
        "x",
    ] {
        let identifier = exact(value);
        assert_eq!(identifier.login_key(), value);
        assert_eq!(identifier.namespace(), &WEBDAV);
    }
    for (left, right) in [
        ("My.Dav", "my.dav"),
        ("dav", " dav"),
        ("dav", "dav "),
        ("\u{C9}", "E\u{301}"),
        ("\u{FF41}", "a"),
    ] {
        assert_ne!(exact(left), exact(right), "{left:?} {right:?}");
    }
    assert_ne!(
        exact("dav"),
        ExactIdentifier::new(ReverseDns::new("com.example.drive.sftp"), "dav").unwrap()
    );
}

/// Empty, over-length, control-character and format-character values are refused with a validation error that never
/// contains the input; both sides of the byte limit, in ASCII and multi-byte text.
#[test]
fn invalid_values_are_refused_without_echoing_them() {
    let longest = "d".repeat(MAX_EXACT_IDENTIFIER_BYTES);
    assert_eq!(
        exact(&longest).login_key().len(),
        MAX_EXACT_IDENTIFIER_BYTES
    );
    let multibyte_fits = format!("{}\u{E9}", "d".repeat(MAX_EXACT_IDENTIFIER_BYTES - 2));
    assert_eq!(exact(&multibyte_fits).login_key(), multibyte_fits);

    let over = "d".repeat(MAX_EXACT_IDENTIFIER_BYTES + 1);
    let multibyte_over = format!("{}\u{E9}", "d".repeat(MAX_EXACT_IDENTIFIER_BYTES - 1));
    for (value, kind) in [
        ("", ValidationErrorKind::Empty),
        (over.as_str(), ValidationErrorKind::TooLong),
        (multibyte_over.as_str(), ValidationErrorKind::TooLong),
        ("secret\n", ValidationErrorKind::ControlChar),
        ("secret\r", ValidationErrorKind::ControlChar),
        ("sec\tret", ValidationErrorKind::ControlChar),
        ("\0secret", ValidationErrorKind::ControlChar),
        ("secret\u{1B}", ValidationErrorKind::ControlChar),
        ("secret\u{7F}", ValidationErrorKind::ControlChar),
        ("secret\u{85}", ValidationErrorKind::ControlChar),
        ("secret\u{9F}", ValidationErrorKind::ControlChar),
        // Invisible format characters (Cf), as the username and email parsers refuse them.
        ("sec\u{200B}ret", ValidationErrorKind::ForbiddenChar),
        ("\u{202E}secret", ValidationErrorKind::ForbiddenChar),
        ("secret\u{AD}", ValidationErrorKind::ForbiddenChar),
        ("\u{FEFF}secret", ValidationErrorKind::ForbiddenChar),
        ("secret\u{E0001}", ValidationErrorKind::ForbiddenChar),
    ] {
        let error = ExactIdentifier::new(WEBDAV, value).unwrap_err();
        assert_eq!(error.kind(), kind, "{value:?}");
        assert_eq!(error.field(), "identifier");
        assert!(error.input().is_none());
        for rendered in [error.to_string(), format!("{error:?}")] {
            assert!(!rendered.contains("secret"), "{rendered}");
            assert!(!rendered.contains("ddd"), "{rendered}");
        }
    }
    assert_eq!(
        ExactIdentifier::new(WEBDAV, &over).unwrap_err().to_string(),
        "identifier must be at most 255 bytes"
    );
}

#[test]
fn debug_shows_the_namespace_and_never_the_value() {
    let identifier = exact("secret.Dav@host");
    let debug = format!("{identifier:?}");
    assert_eq!(
        debug,
        "ExactIdentifier { namespace: \"com.example.drive.webdav\", value: \"<redacted>\" }"
    );
}

/// The bucket material that `LoginBackoffKey` hashes: a login identifier's canonical key alone
/// (no newline), an exact identifier's kind tag, namespace and value on three lines.
#[test]
fn bucket_material_tells_kinds_and_namespaces_apart() {
    let username = LoginIdentifier::parse(" Alice ", &UsernamePolicy::ASCII_4_TO_16).unwrap();
    assert_eq!(username.bucket_material(), "alice");
    assert_eq!(username.login_key(), "alice");
    let email =
        LoginIdentifier::parse("Alice@Example.COM", &UsernamePolicy::ASCII_4_TO_16).unwrap();
    assert_eq!(email.bucket_material(), "alice@example.com");
    assert_eq!(
        exact("My.Dav").bucket_material(),
        "exact\ncom.example.drive.webdav\nMy.Dav"
    );
}
