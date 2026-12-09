use super::SecretEnvelope;
use crate::CryptoError;

#[test]
fn well_formed_envelopes_parse_and_print_as_given() {
    for text in ["v1:AAECAwQFBgcICQoL:c2VhbGVk", "v1:____________________:AA"] {
        let parsed = SecretEnvelope::parse(text).expect("a well-formed envelope");
        assert_eq!(parsed.as_str(), text);
        assert_eq!(parsed.to_string(), text);
    }
}

#[test]
fn anything_else_is_refused_without_quoting_it() {
    use CryptoError::{
        InvalidSecretEnvelope as Invalid, UnsupportedSecretEnvelopeVersion as Version,
    };
    for (text, expected) in [
        ("", Invalid),
        ("a plaintext secret", Invalid),
        ("-----BEGIN PRIVATE KEY-----", Invalid),
        ("v1:AAECAwQFBgcICQoL", Invalid),
        ("v1:AAECAwQFBgcICQoL:c2VhbGVk:extra", Invalid),
        ("v1:AAECAwQFBgcICQ:c2VhbGVk", Invalid),
        ("v1:AAECAwQFBgcICQoL:", Invalid),
        ("v1:AAECAwQFBgcICQoL:not base64!", Invalid),
        (" v1:AAECAwQFBgcICQoL:c2VhbGVk", Version),
        ("v2:AAECAwQFBgcICQoL:c2VhbGVk", Version),
    ] {
        let error = SecretEnvelope::parse(text).expect_err("refused");
        assert_eq!(
            std::mem::discriminant(&error),
            std::mem::discriminant(&expected),
            "{text:?}: {error:?}"
        );
        let message = format!("{error} {error:?}");
        assert!(text.is_empty() || !message.contains(text), "{message}");
    }
}

#[test]
fn debug_hides_the_envelope() {
    let envelope = SecretEnvelope::parse("v1:AAECAwQFBgcICQoL:c2VhbGVk").expect("well-formed");
    assert_eq!(format!("{envelope:?}"), "SecretEnvelope(..)");
}
