#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::{
    SignatureAlgorithm, SignatureError, SignaturePublicKey, SignatureTestKey, SignatureVerifier,
};

const MESSAGE: &[u8] = b"aster-forge-signature-contract";

fn verifier(key: &SignatureTestKey) -> SignatureVerifier {
    SignatureVerifier::new(key.algorithm(), key.public_key().clone()).unwrap()
}

#[test]
fn every_allow_listed_algorithm_verifies_and_rejects_tampering() {
    for algorithm in [
        SignatureAlgorithm::Rs256,
        SignatureAlgorithm::Ps256,
        SignatureAlgorithm::Es256,
        SignatureAlgorithm::Es384,
        SignatureAlgorithm::EdDsa,
    ] {
        let key = SignatureTestKey::generate(algorithm).unwrap();
        let signature = key.sign(MESSAGE).unwrap();
        let verifier = verifier(&key);
        verifier.verify(MESSAGE, &signature).unwrap();
        assert_eq!(
            verifier.verify(b"changed message", &signature),
            Err(SignatureError::InvalidSignature)
        );
        let mut changed = signature;
        changed[0] ^= 1;
        assert_eq!(
            verifier.verify(MESSAGE, &changed),
            Err(SignatureError::InvalidSignature)
        );
        assert_eq!(
            verifier.verify(MESSAGE, &[0_u8; 1]),
            Err(SignatureError::InvalidSignatureEncoding)
        );
    }
}

#[test]
fn algorithm_names_are_exact_and_never_include_none_or_hmac() {
    for (name, algorithm) in [
        ("RS256", SignatureAlgorithm::Rs256),
        ("PS256", SignatureAlgorithm::Ps256),
        ("ES256", SignatureAlgorithm::Es256),
        ("ES384", SignatureAlgorithm::Es384),
        ("EdDSA", SignatureAlgorithm::EdDsa),
    ] {
        assert_eq!(SignatureAlgorithm::from_jose_name(name), Ok(algorithm));
        assert_eq!(algorithm.jose_name(), name);
    }
    for refused in ["none", "None", "HS256", "RS512", "rs256", "", "Ed25519"] {
        assert_eq!(
            SignatureAlgorithm::from_jose_name(refused),
            Err(SignatureError::UnsupportedAlgorithm),
            "{refused}"
        );
    }
}

#[test]
fn a_key_family_cannot_be_used_with_another_algorithms() {
    let rsa = SignatureTestKey::generate(SignatureAlgorithm::Rs256).unwrap();
    let ec = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let ed = SignatureTestKey::generate(SignatureAlgorithm::EdDsa).unwrap();
    for (algorithm, key) in [
        (SignatureAlgorithm::Es256, rsa.public_key()),
        (SignatureAlgorithm::Rs256, ec.public_key()),
        (SignatureAlgorithm::EdDsa, ec.public_key()),
        (SignatureAlgorithm::Es384, ec.public_key()),
    ] {
        assert_eq!(
            SignatureVerifier::new(algorithm, key.clone()).unwrap_err(),
            SignatureError::AlgorithmKeyMismatch
        );
    }
    assert_eq!(
        SignatureVerifier::new(SignatureAlgorithm::Es256, ed.public_key().clone()).unwrap_err(),
        SignatureError::AlgorithmKeyMismatch
    );
}

#[test]
fn malformed_public_keys_fail_at_construction() {
    for (algorithm, key) in [
        (
            SignatureAlgorithm::Rs256,
            SignaturePublicKey::Rsa {
                modulus: vec![1; 255],
                exponent: vec![1, 0, 1],
            },
        ),
        (
            SignatureAlgorithm::Es256,
            SignaturePublicKey::P256 {
                x: vec![0; 32],
                y: vec![0; 32],
            },
        ),
        (
            SignatureAlgorithm::Es384,
            SignaturePublicKey::P384 {
                x: vec![0; 47],
                y: vec![0; 48],
            },
        ),
        (
            SignatureAlgorithm::EdDsa,
            SignaturePublicKey::Ed25519(vec![0; 31]),
        ),
    ] {
        assert_eq!(
            SignatureVerifier::new(algorithm, key).unwrap_err(),
            SignatureError::InvalidPublicKey
        );
    }
}
