use super::SecretEnvelope;
use crate::CryptoError;

/// A 16-byte ciphertext, the shortest `encrypt_secret` writes (an empty plaintext's tag).
const CIPHERTEXT: &str = "c2VhbGVkLCAxNiBieXRlcw";

#[test]
fn well_formed_envelopes_parse_and_print_as_given() {
    for text in [
        format!("v1:AAECAwQFBgcICQoL:{CIPHERTEXT}"),
        "v1:________________:AAAAAAAAAAAAAAAAAAAAAA".to_owned(),
        format!("v1:AAECAwQFBgcICQoL:{CIPHERTEXT}{CIPHERTEXT}"),
    ] {
        let parsed = SecretEnvelope::parse(&text).expect("a well-formed envelope");
        assert_eq!(parsed.as_str(), text);
        assert_eq!(parsed.to_string(), text);
    }
}

#[test]
fn anything_else_is_refused_without_quoting_it() {
    use CryptoError::{
        InvalidSecretEnvelope as Invalid, UnsupportedSecretEnvelopeVersion as Version,
    };
    let refused = [
        ("", Invalid),
        ("a plaintext secret", Invalid),
        ("-----BEGIN PRIVATE KEY-----", Invalid),
        ("v1:AAECAwQFBgcICQoL", Invalid),
        ("v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw:extra", Invalid),
        // A nonce of 11 and of 13 bytes.
        ("v1:AAECAwQFBgcICQ:c2VhbGVkLCAxNiBieXRlcw", Invalid),
        ("v1:AAECAwQFBgcICQoLDA:c2VhbGVkLCAxNiBieXRlcw", Invalid),
        ("v1:AAECAwQFBgcICQoL:", Invalid),
        // A 15-byte ciphertext: shorter than the GCM tag, so `encrypt_secret` never wrote it.
        ("v1:AAECAwQFBgcICQoL:c2VhbGVkIDE1IGJ5dGVz", Invalid),
        ("v1:AAECAwQFBgcICQoL:AA", Invalid),
        ("v1:AAECAwQFBgcICQoL:not base64!", Invalid),
        // Padding, the standard alphabet, and a non-canonical last character are refused: each
        // byte string has exactly one accepted text.
        ("v1:AAECAwQFBgcICQoL=:c2VhbGVkLCAxNiBieXRlcw", Invalid),
        ("v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw==", Invalid),
        ("v1:++++++++++++++++:c2VhbGVkLCAxNiBieXRlcw", Invalid),
        ("v1:////////////////:c2VhbGVkLCAxNiBieXRlcw", Invalid),
        ("v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcx", Invalid),
        (" v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw", Version),
        ("v2:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw", Version),
    ];
    for (text, expected) in refused {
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

/// What `encrypt_secret` writes is a well-formed envelope, from the empty plaintext (a tag-only
/// ciphertext) up.
#[cfg(feature = "secret-envelope")]
#[test]
fn what_encrypt_secret_writes_parses() {
    for plaintext in [&b""[..], &b"x"[..], &[0xa5; 1024][..]] {
        let envelope = crate::encrypt_secret(b"format test key", b"format:v1", b"aad", plaintext)
            .expect("encrypts");
        let parsed = SecretEnvelope::parse(&envelope).expect("the sealer's own output");
        assert_eq!(parsed.as_str(), envelope);
    }
}

#[test]
fn debug_hides_the_envelope() {
    let text = format!("v1:AAECAwQFBgcICQoL:{CIPHERTEXT}");
    let envelope = SecretEnvelope::parse(&text).expect("well-formed");
    assert_eq!(format!("{envelope:?}"), "SecretEnvelope(..)");
}
