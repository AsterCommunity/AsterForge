//! `Display` of the crypto errors: fixed text with names and bounded numbers only.

use super::*;

#[cfg(feature = "password")]
#[test]
fn password_hash_errors_have_fixed_text() {
    assert_eq!(
        CryptoError::UnsupportedPasswordHash(UnsupportedPasswordHash::Algorithm).to_string(),
        "the stored password hash is not supported: the algorithm is not argon2id"
    );
    assert_eq!(
        CryptoError::InvalidPasswordHashParams(argon2::password_hash::Error::ParamsInvalid)
            .to_string(),
        "the stored password hash has invalid Argon2 parameters"
    );
    let error = CryptoError::InvalidPasswordHashPolicy {
        field: "output_length",
        problem: PasswordHashPolicyProblem::OutOfRange { min: 10, max: 64 },
    };
    assert_eq!(
        error.to_string(),
        "invalid password hash policy output_length: must be between 10 and 64 bytes"
    );
}

#[cfg(feature = "password")]
#[test]
fn library_errors_are_sources_not_text() {
    let error = CryptoError::PasswordHashing(argon2::password_hash::Error::OutOfMemory);
    assert_eq!(error.to_string(), "password hashing failed");
    assert!(std::error::Error::source(&error).is_some());
}
