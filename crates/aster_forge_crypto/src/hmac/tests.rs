#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::*;

/// Test case 1 (key 0x0b × 20, "Hi There") and case 2 ("Jefe") for every algorithm: RFC 2202
/// for SHA-1, RFC 4231 for the others.
const VECTORS: [(HmacAlgorithm, &[u8], &[u8], &str); 8] = [
    (
        HmacAlgorithm::Sha1,
        &[0x0b; 20],
        b"Hi There",
        "b617318655057264e28bc0b6fb378c8ef146be00",
    ),
    (
        HmacAlgorithm::Sha1,
        b"Jefe",
        b"what do ya want for nothing?",
        "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79",
    ),
    (
        HmacAlgorithm::Sha256,
        &[0x0b; 20],
        b"Hi There",
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
    ),
    (
        HmacAlgorithm::Sha256,
        b"Jefe",
        b"what do ya want for nothing?",
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
    ),
    (
        HmacAlgorithm::Sha384,
        &[0x0b; 20],
        b"Hi There",
        concat!(
            "afd03944d84895626b0825f4ab46907f15f9dadbe4101ec682aa034c7cebc59c",
            "faea9ea9076ede7f4af152e8b2fa9cb6"
        ),
    ),
    (
        HmacAlgorithm::Sha384,
        b"Jefe",
        b"what do ya want for nothing?",
        concat!(
            "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e",
            "8e2240ca5e69e2c78b3239ecfab21649"
        ),
    ),
    (
        HmacAlgorithm::Sha512,
        &[0x0b; 20],
        b"Hi There",
        concat!(
            "87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cde",
            "daa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854"
        ),
    ),
    (
        HmacAlgorithm::Sha512,
        b"Jefe",
        b"what do ya want for nothing?",
        concat!(
            "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea250554",
            "9758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
        ),
    ),
];

#[test]
fn every_algorithm_matches_rfc_2202_and_rfc_4231() {
    for (algorithm, key, data, expected) in VECTORS {
        let tag = hmac_sign(algorithm, key, data).unwrap();
        assert_eq!(bytes_to_hex(tag.as_bytes()), expected, "{algorithm:?}");
        hmac_verify(algorithm, key, data, tag.as_bytes()).unwrap();
    }
}

/// A wrong, truncated, extended or other-algorithm tag is `MacMismatch`, never accepted.
#[test]
fn every_wrong_tag_is_a_mismatch() {
    for (algorithm, key, data, _) in VECTORS {
        let tag = hmac_sign(algorithm, key, data).unwrap();
        let bytes = tag.as_bytes();
        let mut flipped = bytes.to_vec();
        flipped[0] ^= 1;
        let mut extended = bytes.to_vec();
        extended.push(0);
        let other = match algorithm {
            HmacAlgorithm::Sha1 | HmacAlgorithm::Sha256 => HmacAlgorithm::Sha384,
            HmacAlgorithm::Sha384 | HmacAlgorithm::Sha512 => HmacAlgorithm::Sha256,
        };
        for (case, candidate) in [
            ("flipped", flipped.as_slice()),
            ("truncated", &bytes[..bytes.len() - 1]),
            ("extended", extended.as_slice()),
            ("empty", &[][..]),
        ] {
            assert!(
                matches!(
                    hmac_verify(algorithm, key, data, candidate),
                    Err(CryptoError::MacMismatch)
                ),
                "{algorithm:?} {case}"
            );
        }
        assert!(matches!(
            hmac_verify(algorithm, key, b"other data", bytes),
            Err(CryptoError::MacMismatch)
        ));
        assert!(matches!(
            hmac_verify(other, key, data, bytes),
            Err(CryptoError::MacMismatch)
        ));
    }
}

/// Each tag has its algorithm's output length.
#[test]
fn tags_have_the_output_length_of_their_algorithm() {
    for (algorithm, length) in [
        (HmacAlgorithm::Sha1, 20),
        (HmacAlgorithm::Sha256, 32),
        (HmacAlgorithm::Sha384, 48),
        (HmacAlgorithm::Sha512, 64),
    ] {
        assert_eq!(
            hmac_sign(algorithm, b"key", b"data")
                .unwrap()
                .as_bytes()
                .len(),
            length,
            "{algorithm:?}"
        );
    }
}
