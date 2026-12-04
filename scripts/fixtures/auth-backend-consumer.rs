//! Standalone consumer: its workspace and dependency resolution are independent of Forge's.
//! The JWT part compiles only with a backend; the rest checks that the non-JWT features work
//! on their own.

fn main() {
    #[cfg(any(feature = "aws-lc-rs", feature = "rust-crypto"))]
    jwt::run();
    #[cfg(feature = "password")]
    assert!(aster_forge_auth::PasswordHashRuntime::new(1).is_ok());
    #[cfg(feature = "login-backoff")]
    assert!(!aster_forge_auth::LoginBackoff::disabled().is_enabled());
    #[cfg(feature = "credentials")]
    assert_eq!(
        aster_forge_auth::CredentialLimits::default().max_password_bytes(),
        aster_forge_auth::DEFAULT_MAX_PASSWORD_BYTES
    );
}

#[cfg(any(feature = "aws-lc-rs", feature = "rust-crypto"))]
mod jwt {
    use aster_forge_auth::{
        AccountPublicId, AuthTokenType, JwtAlgorithm, JwtKey, JwtPolicy, JwtSigner, JwtVerifier,
        RandomIdSource, Restriction, SessionId, SessionVersion,
    };
    use aster_forge_utils::time::SystemClock;
    use std::sync::Arc;

    /// Signs and verifies with no provider installed: jsonwebtoken picks the one backend compiled.
    pub fn run() {
        for algorithm in [
            JwtAlgorithm::Hs256,
            JwtAlgorithm::Hs384,
            JwtAlgorithm::Hs512,
        ] {
            let key = JwtKey::hmac([42; 64]).unwrap();
            let policy = JwtPolicy::new("product", "local-web", 60, 600)
                .unwrap()
                .with_algorithm(algorithm);
            let clock = Arc::new(SystemClock);
            let signer = JwtSigner::new(
                key.clone(),
                policy.clone(),
                clock.clone(),
                Arc::new(RandomIdSource),
            );
            let verifier = JwtVerifier::new(key, policy, clock);
            let pair = signer
                .issue(
                    AccountPublicId::generate(),
                    SessionId::new("s").unwrap(),
                    SessionVersion::new(7),
                    Restriction::None,
                )
                .unwrap();
            assert!(
                verifier
                    .verify(&pair.access_token, AuthTokenType::Access)
                    .is_ok()
            );
            assert!(
                verifier
                    .verify(&pair.refresh_token, AuthTokenType::Refresh)
                    .is_ok()
            );
        }
    }
}
