//! [`CryptoError`]: typed failures of the crypto helpers, with fixed `Display` text (#307).
//!
//! The variants are the same with every feature set, so a product's exhaustive match does not
//! depend on the features it enables. That is why the library errors of the optional `argon2`
//! and `hmac` dependencies are kept as type-erased sources ([`LibraryError`]).

/// A library error kept as a `source()`: Argon2's PHC or hashing error, or the HMAC key error.
/// Their `Display` is fixed library text; none quotes a password, a hash or a key.
pub type LibraryError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Errors produced by cryptographic helper functions.
///
/// `Display` is fixed text with at most a parameter name and bounded numbers: never a password,
/// a stored hash, a key or a tag.
#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    /// A stored password hash is not a PHC string. The source is the PHC parser's reason.
    #[error("the stored password hash is malformed")]
    MalformedPasswordHash(#[source] LibraryError),

    /// A stored password hash's Argon2 parameters do not parse. The source is Argon2's reason.
    #[error("the stored password hash has invalid Argon2 parameters")]
    InvalidPasswordHashParams(#[source] LibraryError),

    /// A stored password hash is well-formed but not one this crate verifies.
    #[error("the stored password hash is not supported: {0}")]
    UnsupportedPasswordHash(UnsupportedPasswordHash),

    /// The Argon2 implementation failed while hashing, or while verifying for a reason other than
    /// a wrong password. The source is Argon2's error.
    #[error("password hashing failed")]
    PasswordHashing(#[source] LibraryError),

    /// A password-hash policy value is refused.
    #[error("invalid password hash policy {field}: {problem}")]
    InvalidPasswordHashPolicy {
        /// The value: `output_length`, `max_output_length`, `verification_limits`,
        /// `work_factor`, or a work-factor dimension (`m`, `t`, `p`, `output_length`).
        field: &'static str,
        /// Why it was refused.
        problem: PasswordHashPolicyProblem,
    },

    /// A stored password hash exceeds the configured verification resource budget.
    #[error("password hash parameter {parameter}={actual} exceeds verification limit {maximum}")]
    PasswordHashVerificationLimit {
        /// PHC parameter or derived value that exceeded the limit.
        parameter: &'static str,
        /// Value read from the stored password hash.
        actual: u64,
        /// Maximum value accepted by the verification policy.
        maximum: u64,
    },

    /// The HMAC implementation refused the key. HMAC accepts keys of any length, so this does not
    /// happen with the algorithms of `HmacAlgorithm` (feature `hmac`).
    #[error("the HMAC key was refused")]
    MessageAuthentication(#[source] LibraryError),

    /// A message authentication tag does not match the data and key.
    #[error("message authentication tag mismatch")]
    MacMismatch,

    /// The caller supplied an invalid product-owned secret-envelope context or policy value.
    #[error("invalid secret envelope policy")]
    InvalidSecretEnvelopePolicy,

    /// The stored secret envelope is malformed.
    #[error("invalid secret envelope")]
    InvalidSecretEnvelope,

    /// The stored secret envelope uses an unsupported version.
    #[error("unsupported secret envelope version")]
    UnsupportedSecretEnvelopeVersion,

    /// The encryption key could not be derived for the supplied context.
    #[error("secret envelope key derivation failed")]
    SecretEnvelopeKeyDerivation,

    /// Authenticated encryption failed.
    #[error("secret envelope encryption failed")]
    SecretEnvelopeEncryption,

    /// Authentication or decryption failed.
    #[error("secret envelope authentication failed")]
    SecretEnvelopeAuthentication,
}

/// Why a well-formed stored password hash is not supported
/// ([`CryptoError::UnsupportedPasswordHash`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsupportedPasswordHash {
    /// The algorithm is not `argon2id`.
    Algorithm,
    /// The Argon2 version is missing or not 19 (`0x13`).
    Version,
    /// The hash has no salt.
    MissingSalt,
    /// The hash has no output.
    MissingOutput,
    /// The hash uses Argon2's `keyid` or associated `data` parameters.
    KeyIdOrData,
}

impl std::fmt::Display for UnsupportedPasswordHash {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Algorithm => "the algorithm is not argon2id",
            Self::Version => "the Argon2 version is missing or not 19",
            Self::MissingSalt => "it has no salt",
            Self::MissingOutput => "it has no output",
            Self::KeyIdOrData => "Argon2 keyid and associated data are not supported",
        })
    }
}

/// Why a password-hash policy value was refused ([`CryptoError::InvalidPasswordHashPolicy`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordHashPolicyProblem {
    /// A length is outside the range the PHC encoding accepts.
    OutOfRange {
        /// The minimum in bytes.
        min: usize,
        /// The maximum in bytes.
        max: usize,
    },
    /// A verification limit is below the Argon2 minimum.
    BelowArgon2Minimum,
    /// The work factor's value exceeds the policy's verification limit, so the policy could not
    /// verify the hashes it creates.
    ExceedsVerificationLimit {
        /// The work factor's value.
        actual: u64,
        /// The verification limit.
        maximum: u64,
    },
    /// Argon2 refuses the parameters (a cost below its minimum or above its maximum).
    Argon2Rejected,
}

impl std::fmt::Display for PasswordHashPolicyProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OutOfRange { min, max } => {
                write!(formatter, "must be between {min} and {max} bytes")
            }
            Self::BelowArgon2Minimum => formatter.write_str("is below the Argon2 minimum"),
            Self::ExceedsVerificationLimit { actual, maximum } => {
                write!(
                    formatter,
                    "{actual} exceeds the verification limit {maximum}"
                )
            }
            Self::Argon2Rejected => formatter.write_str("is refused by Argon2"),
        }
    }
}

#[cfg(all(test, feature = "password"))]
mod tests;
