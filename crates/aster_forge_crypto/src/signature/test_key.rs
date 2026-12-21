//! Test-only signing keys generated or backed by AWS-LC. Available only with `test-support`.
#![expect(
    clippy::map_err_ignore,
    reason = "test fixtures deliberately map library failures to fixed errors"
)]

use super::{SignatureAlgorithm, SignaturePublicKey};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED_SIGNING, ECDSA_P384_SHA384_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair,
    KeyPair as _, RSA_PKCS1_SHA256, RSA_PSS_SHA256, RsaKeyPair,
};
use base64::Engine as _;

const RSA_PKCS8_BASE64: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDTq7ENaWi01kFuW8Au0VC8C8G6DkqI+/mQLKqGwT0t6PxNeUKK55ec/fcKE0MI3oOBrpUe0iASRtY+A7zN9OP0UoSTQWV31zHGk6Pf5eBslFrYhQHuutdTWuSlOcUhHJfpY6Zyd38Bpa+XY1M96yh6zgB+QzkhTWsuGM7ClrlRoqHSwcSYzY70fA0WJSIHlM7ewHmguQ/uZC+dZvgGwXIZsr5IsADDEZQq7nC33Sjek0bXo7UEptHTkI4x7jpBbKMaUC6oFCngrIi8s10cBEqgj4LHdtYKiG3j4TWlMQS6FGBlW4P5s1Zx6BMgPqSLL8w+YhpNtHo/GfHBqRxk7blBAgMBAAECggEADf6jBRz8BEDKMK62RSInsVchpth9CxOFy4d4etJZ5igqTkD/Kknnl0SfSbY+T17O2Qse5tvDrRGr5ou+tutDCwtNoqLHP6Ylr1hhlFMRhHxGiVw55XvK8sLmrRnls6u9S3wALD9EUWqP8nVpsoVSttPZ6n8tTstck76mJO1sMT5tn5kEdxMd85iiZzKLOgIcdX6RuDnoup3V/19Lf/4O81nTudamRliS/jrnXfIFT090C/ekwGE0QV3b9WtIZsaLSVN9zEA5+MP9ecs3SPRaacJ1JH0ubarT/d/5VOuQ6OQDCsiun9FcDl8AmVPV2DJzwz+eHIOoqYh7b7EvolZmRQKBgQDyvGCaFUZAdR8OksTubPgtRQ8uFGJgOijLjeF5EwKEK5mtSQPI8ewEclDoJi3yiT4tKWtPLKoPN0W5A2mm7kTz5kvtJJGkEAWaJ+oQgYqj2TWJc66z6XE4JOGMnJL2qB/OeiH79XlJ/edonBUl2h8P20Goa9kjrUOi35T7UbESwwKBgQDfPL6hFbiFGxFAdUIpw4kMNOXdbrOfx7IMm5Ya+CTZKxVH2JkChphHEADBS9PEwloKxGTnHNHjfDRNsQO6uo0BZKdfXXW/eqG38Y/8TTfQIQt138kkgF+5GguVISRqkJJSTNf2tKUcmSlQ3sR0ljmQRWLj5tVNKhTgkVYpuqv7qwKBgQDikKgOSfs3oNprLN05umZvQr1ngklMjhyT2otxCihYG6YmUzeAMSbeA6G2/iP29NkfKEDsNsFI0It4pFHSKSYdDYEjCPYTz4ybFdRosbEpPE23TU3syeEOyYXpTB/0sHp3rBHaboZWZPLA9qbanNxPXZTMUlXr8gZmmRAjAF4qJwKBgEwI8p0HOuwLRhsAVWLIOPuxYMHFHOVFLT3iGIRjFJnrdLod6i/UDDXYG4m6/Aw+blDQh9W4GT00ZtQ3gJ+vPqvEzsVKnfp0GHUAkBxNaL85IiAp8ua92ty/JEbNHQw25b+mcMCU0tAk0s+6sItNR5n+KCqbyvcXaDj9B6366O01AoGBALZNM74BoY5AFmPLq9wTKnedl2Bs/fgCanrOfWRTV/S6sr7L9KmZ5Usn1QAPN8UXuwEjyJ8K1Hf64EhHv9ulHjcUjn7PorSGG426owGnqvRttaR4tjzpzMXZSpZWL0CbjllUQngEU18ErN9zXx/l7KgPHVkYLoV/vvvbd0utJgpJ";
const RSA_MODULUS: &str = "06uxDWlotNZBblvALtFQvAvBug5KiPv5kCyqhsE9Lej8TXlCiueXnP33ChNDCN6Dga6VHtIgEkbWPgO8zfTj9FKEk0Fld9cxxpOj3-XgbJRa2IUB7rrXU1rkpTnFIRyX6WOmcnd_AaWvl2NTPesoes4AfkM5IU1rLhjOwpa5UaKh0sHEmM2O9HwNFiUiB5TO3sB5oLkP7mQvnWb4BsFyGbK-SLAAwxGUKu5wt90o3pNG16O1BKbR05COMe46QWyjGlAuqBQp4KyIvLNdHARKoI-Cx3bWCoht4-E1pTEEuhRgZVuD-bNWcegTID6kiy_MPmIaTbR6PxnxwakcZO25QQ";
const RSA_EXPONENT: &str = "AQAB";

/// A generated key that can sign JOSE test inputs without exposing signing in production.
pub struct SignatureTestKey {
    algorithm: SignatureAlgorithm,
    public_key: SignaturePublicKey,
    private: TestPrivateKey,
}

enum TestPrivateKey {
    Rsa(RsaKeyPair),
    P256(EcdsaKeyPair),
    P384(EcdsaKeyPair),
    Ed25519(Ed25519KeyPair),
}

impl SignatureTestKey {
    /// Creates a deterministic Ed25519 fixture from a 32-byte test seed.
    ///
    /// # Errors
    ///
    /// Returns [`TestKeyError::GenerationFailed`] if AWS-LC rejects the seed.
    pub fn ed25519_from_seed(seed: [u8; 32]) -> Result<Self, TestKeyError> {
        let key = Ed25519KeyPair::from_seed_unchecked(&seed)
            .map_err(|_| TestKeyError::GenerationFailed)?;
        Ok(Self {
            algorithm: SignatureAlgorithm::EdDsa,
            public_key: SignaturePublicKey::Ed25519(key.public_key().as_ref().to_vec()),
            private: TestPrivateKey::Ed25519(key),
        })
    }

    /// Generates (or loads the fixed RSA fixture for) one test key for `algorithm`.
    ///
    /// # Errors
    ///
    /// Returns [`TestKeyError`] if AWS-LC cannot generate or parse the key.
    pub fn generate(algorithm: SignatureAlgorithm) -> Result<Self, TestKeyError> {
        let (public_key, private) = match algorithm {
            SignatureAlgorithm::Rs256 | SignatureAlgorithm::Ps256 => {
                let der = base64::engine::general_purpose::STANDARD
                    .decode(RSA_PKCS8_BASE64)
                    .map_err(|_| TestKeyError::GenerationFailed)?;
                let key =
                    RsaKeyPair::from_pkcs8(&der).map_err(|_| TestKeyError::GenerationFailed)?;
                (
                    SignaturePublicKey::Rsa {
                        modulus: decode_base64url(RSA_MODULUS)?,
                        exponent: decode_base64url(RSA_EXPONENT)?,
                    },
                    TestPrivateKey::Rsa(key),
                )
            }
            SignatureAlgorithm::Es256 => {
                let key = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING)
                    .map_err(|_| TestKeyError::GenerationFailed)?;
                let bytes = key.public_key().as_ref();
                if bytes.len() != 65 || bytes.first() != Some(&4) {
                    return Err(TestKeyError::GenerationFailed);
                }
                let (x, y) = bytes
                    .get(1..)
                    .and_then(|rest| rest.split_at_checked(32))
                    .ok_or(TestKeyError::GenerationFailed)?;
                (
                    SignaturePublicKey::P256 {
                        x: x.to_vec(),
                        y: y.to_vec(),
                    },
                    TestPrivateKey::P256(key),
                )
            }
            SignatureAlgorithm::Es384 => {
                let key = EcdsaKeyPair::generate(&ECDSA_P384_SHA384_FIXED_SIGNING)
                    .map_err(|_| TestKeyError::GenerationFailed)?;
                let bytes = key.public_key().as_ref();
                if bytes.len() != 97 || bytes.first() != Some(&4) {
                    return Err(TestKeyError::GenerationFailed);
                }
                let (x, y) = bytes
                    .get(1..)
                    .and_then(|rest| rest.split_at_checked(48))
                    .ok_or(TestKeyError::GenerationFailed)?;
                (
                    SignaturePublicKey::P384 {
                        x: x.to_vec(),
                        y: y.to_vec(),
                    },
                    TestPrivateKey::P384(key),
                )
            }
            SignatureAlgorithm::EdDsa => {
                let key = Ed25519KeyPair::generate().map_err(|_| TestKeyError::GenerationFailed)?;
                (
                    SignaturePublicKey::Ed25519(key.public_key().as_ref().to_vec()),
                    TestPrivateKey::Ed25519(key),
                )
            }
        };
        Ok(Self {
            algorithm,
            public_key,
            private,
        })
    }

    /// The algorithm bound to this fixture.
    #[must_use]
    pub const fn algorithm(&self) -> SignatureAlgorithm {
        self.algorithm
    }

    /// The public key whose parameters a test serializes as a JWK.
    #[must_use]
    pub const fn public_key(&self) -> &SignaturePublicKey {
        &self.public_key
    }

    /// Signs `message` in the exact JOSE signature encoding for this fixture.
    ///
    /// # Errors
    ///
    /// Returns [`TestKeyError::SigningFailed`] if AWS-LC refuses the operation.
    pub fn sign(&self, message: &[u8]) -> Result<Vec<u8>, TestKeyError> {
        let random = SystemRandom::new();
        match (&self.private, self.algorithm) {
            (TestPrivateKey::Rsa(key), SignatureAlgorithm::Rs256) => {
                let mut signature = vec![0_u8; key.public_modulus_len()];
                key.sign(&RSA_PKCS1_SHA256, &random, message, &mut signature)
                    .map_err(|_| TestKeyError::SigningFailed)?;
                Ok(signature)
            }
            (TestPrivateKey::Rsa(key), SignatureAlgorithm::Ps256) => {
                let mut signature = vec![0_u8; key.public_modulus_len()];
                key.sign(&RSA_PSS_SHA256, &random, message, &mut signature)
                    .map_err(|_| TestKeyError::SigningFailed)?;
                Ok(signature)
            }
            (TestPrivateKey::P256(key), SignatureAlgorithm::Es256)
            | (TestPrivateKey::P384(key), SignatureAlgorithm::Es384) => key
                .sign(&random, message)
                .map(|signature| signature.as_ref().to_vec())
                .map_err(|_| TestKeyError::SigningFailed),
            (TestPrivateKey::Ed25519(key), SignatureAlgorithm::EdDsa) => {
                Ok(key.sign(message).as_ref().to_vec())
            }
            _ => Err(TestKeyError::SigningFailed),
        }
    }
}

fn decode_base64url(value: &str) -> Result<Vec<u8>, TestKeyError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| TestKeyError::GenerationFailed)
}

/// Fixed failures of the test-only signing fixture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TestKeyError {
    /// AWS-LC could not generate or parse the fixture key.
    #[error("test signing key generation failed")]
    GenerationFailed,
    /// AWS-LC could not sign the test input.
    #[error("test signing failed")]
    SigningFailed,
}
