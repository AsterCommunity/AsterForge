//! Allow-listed asymmetric signature verification backed by AWS-LC.
//!
//! The facade binds an algorithm to a parsed public key at construction. Inputs cannot choose
//! padding, hash, curve, salt length or fallback algorithms, and AWS-LC types never cross this
//! boundary.

use aws_lc_rs::signature::{self, ParsedPublicKey, RsaPublicKeyComponents};

#[cfg(feature = "test-support")]
mod test_key;
#[cfg(feature = "test-support")]
pub use test_key::{SignatureTestKey, TestKeyError};

/// Algorithms available to JOSE ID-token verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignatureAlgorithm {
    /// RSASSA-PKCS1-v1_5 with SHA-256.
    Rs256,
    /// RSASSA-PSS with SHA-256 and the JWA-fixed SHA-256 salt length.
    Ps256,
    /// ECDSA P-256 with SHA-256 over the JOSE fixed-width `R || S` signature.
    Es256,
    /// ECDSA P-384 with SHA-384 over the JOSE fixed-width `R || S` signature.
    Es384,
    /// Pure Ed25519 (`EdDSA`); Ed448 and Ed25519ph are not accepted.
    EdDsa,
}

impl SignatureAlgorithm {
    /// Parses one exact, case-sensitive JOSE `alg` name.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::UnsupportedAlgorithm`] for every name outside the static
    /// allow-list, including `none` and HMAC algorithms.
    pub fn from_jose_name(value: &str) -> Result<Self, SignatureError> {
        match value {
            "RS256" => Ok(Self::Rs256),
            "PS256" => Ok(Self::Ps256),
            "ES256" => Ok(Self::Es256),
            "ES384" => Ok(Self::Es384),
            "EdDSA" => Ok(Self::EdDsa),
            _ => Err(SignatureError::UnsupportedAlgorithm),
        }
    }

    /// The exact JOSE `alg` name.
    #[must_use]
    pub const fn jose_name(self) -> &'static str {
        match self {
            Self::Rs256 => "RS256",
            Self::Ps256 => "PS256",
            Self::Es256 => "ES256",
            Self::Es384 => "ES384",
            Self::EdDsa => "EdDSA",
        }
    }
}

/// A public key in the canonical parameter shape used by JOSE.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignaturePublicKey {
    /// RSA modulus and public exponent, unsigned big-endian without a leading zero byte.
    Rsa {
        /// Modulus.
        modulus: Vec<u8>,
        /// Public exponent.
        exponent: Vec<u8>,
    },
    /// P-256 affine coordinates, each exactly 32 bytes.
    P256 {
        /// Affine X coordinate.
        x: Vec<u8>,
        /// Affine Y coordinate.
        y: Vec<u8>,
    },
    /// P-384 affine coordinates, each exactly 48 bytes.
    P384 {
        /// Affine X coordinate.
        x: Vec<u8>,
        /// Affine Y coordinate.
        y: Vec<u8>,
    },
    /// A raw 32-byte Ed25519 public key.
    Ed25519(Vec<u8>),
}

/// A parsed public key permanently bound to one allowed algorithm.
#[derive(Clone)]
pub struct SignatureVerifier {
    algorithm: SignatureAlgorithm,
    key: ParsedPublicKey,
    signature_len: usize,
}

impl SignatureVerifier {
    /// Validates and parses `key`, binding it to `algorithm`.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::AlgorithmKeyMismatch`] when the key family cannot implement the
    /// algorithm, or [`SignatureError::InvalidPublicKey`] when the key encoding or size is not
    /// accepted. No underlying AWS-LC error is retained.
    #[expect(
        clippy::map_err_ignore,
        reason = "AWS-LC key errors are deliberately collapsed to one fixed public-key failure"
    )]
    pub fn new(
        algorithm: SignatureAlgorithm,
        key: SignaturePublicKey,
    ) -> Result<Self, SignatureError> {
        let (parsed, signature_len) = match (algorithm, key) {
            (
                SignatureAlgorithm::Rs256 | SignatureAlgorithm::Ps256,
                SignaturePublicKey::Rsa { modulus, exponent },
            ) => {
                validate_rsa_components(&modulus, &exponent)?;
                let algorithm = if algorithm == SignatureAlgorithm::Rs256 {
                    &signature::RSA_PKCS1_2048_8192_SHA256
                } else {
                    &signature::RSA_PSS_2048_8192_SHA256
                };
                let parsed = RsaPublicKeyComponents {
                    n: &modulus,
                    e: &exponent,
                }
                .to_parsed_public_key(algorithm)
                .map_err(|_| SignatureError::InvalidPublicKey)?;
                (parsed, modulus.len())
            }
            (SignatureAlgorithm::Es256, SignaturePublicKey::P256 { x, y }) => {
                let bytes = uncompressed_point(&x, &y, 32)?;
                let parsed = ParsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, bytes)
                    .map_err(|_| SignatureError::InvalidPublicKey)?;
                (parsed, 64)
            }
            (SignatureAlgorithm::Es384, SignaturePublicKey::P384 { x, y }) => {
                let bytes = uncompressed_point(&x, &y, 48)?;
                let parsed = ParsedPublicKey::new(&signature::ECDSA_P384_SHA384_FIXED, bytes)
                    .map_err(|_| SignatureError::InvalidPublicKey)?;
                (parsed, 96)
            }
            (SignatureAlgorithm::EdDsa, SignaturePublicKey::Ed25519(key)) => {
                if key.len() != 32 {
                    return Err(SignatureError::InvalidPublicKey);
                }
                let parsed = ParsedPublicKey::new(&signature::ED25519, key)
                    .map_err(|_| SignatureError::InvalidPublicKey)?;
                (parsed, 64)
            }
            _ => return Err(SignatureError::AlgorithmKeyMismatch),
        };
        Ok(Self {
            algorithm,
            key: parsed,
            signature_len,
        })
    }

    /// Verifies `signature` over `message` with this verifier's fixed algorithm and key.
    ///
    /// # Errors
    ///
    /// Returns [`SignatureError::InvalidSignatureEncoding`] for a signature of the wrong shape or
    /// length, and [`SignatureError::InvalidSignature`] when a correctly shaped signature does
    /// not verify.
    #[expect(
        clippy::map_err_ignore,
        reason = "AWS-LC verification errors are deliberately collapsed to one fixed failure"
    )]
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), SignatureError> {
        if signature.len() != self.signature_len {
            return Err(SignatureError::InvalidSignatureEncoding);
        }
        self.key
            .verify_sig(message, signature)
            .map_err(|_| SignatureError::InvalidSignature)
    }

    /// The fixed algorithm of this verifier.
    #[must_use]
    pub const fn algorithm(&self) -> SignatureAlgorithm {
        self.algorithm
    }
}

impl std::fmt::Debug for SignatureVerifier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SignatureVerifier")
            .field("algorithm", &self.algorithm)
            .finish_non_exhaustive()
    }
}

/// Fixed verification failures. Variants never retain library messages or key material.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SignatureError {
    /// The JOSE algorithm is outside the static allow-list.
    #[error("unsupported signature algorithm")]
    UnsupportedAlgorithm,
    /// The algorithm and public-key family cannot be used together.
    #[error("signature algorithm and public key type do not match")]
    AlgorithmKeyMismatch,
    /// The public key encoding, size or curve point is invalid.
    #[error("invalid signature public key")]
    InvalidPublicKey,
    /// The signature is not in the fixed-width form required by the algorithm.
    #[error("invalid signature encoding")]
    InvalidSignatureEncoding,
    /// The signature does not verify over the supplied message.
    #[error("signature verification failed")]
    InvalidSignature,
}

fn validate_rsa_components(modulus: &[u8], exponent: &[u8]) -> Result<(), SignatureError> {
    let first = modulus.first().ok_or(SignatureError::InvalidPublicKey)?;
    let leading_bits = 8_u32.saturating_sub(first.leading_zeros());
    let modulus_bits = modulus
        .len()
        .checked_sub(1)
        .and_then(|bytes| bytes.checked_mul(8))
        .and_then(|bits| {
            usize::try_from(leading_bits)
                .ok()
                .and_then(|leading| bits.checked_add(leading))
        })
        .ok_or(SignatureError::InvalidPublicKey)?;
    if *first == 0
        || exponent.first() == Some(&0)
        || !(2048..=8192).contains(&modulus_bits)
        || !(1..=5).contains(&exponent.len())
    {
        return Err(SignatureError::InvalidPublicKey);
    }
    Ok(())
}

fn uncompressed_point(x: &[u8], y: &[u8], width: usize) -> Result<Vec<u8>, SignatureError> {
    if x.len() != width || y.len() != width {
        return Err(SignatureError::InvalidPublicKey);
    }
    let mut point = Vec::with_capacity(1_usize.saturating_add(width.saturating_mul(2)));
    point.push(0x04);
    point.extend_from_slice(x);
    point.extend_from_slice(y);
    Ok(point)
}

#[cfg(all(test, feature = "test-support"))]
mod tests;
