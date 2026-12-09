//! Standalone consumer: its workspace and dependency resolution are independent of Forge's.
//! Exercises each capability without relying on features unified by the Forge workspace.

fn main() {
    #[cfg(feature = "tokens")]
    jwt::run();
    #[cfg(feature = "password")]
    {
        let concurrency: aster_forge_auth::credentials::PasswordHashConcurrency =
            "2".parse().unwrap();
        let _runtime = aster_forge_auth::credentials::PasswordHashRuntime::new(concurrency);
    }
    #[cfg(feature = "credentials")]
    assert!(!aster_forge_auth::credentials::LoginBackoff::disabled().is_enabled());
    #[cfg(feature = "credentials")]
    assert_eq!(
        aster_forge_auth::credentials::CredentialLimits::default().max_password_bytes(),
        aster_forge_auth::credentials::DEFAULT_MAX_PASSWORD_BYTES
    );
}

#[cfg(feature = "tokens")]
mod jwt {
    use aster_forge_auth::shared::{AccountPublicId, SessionId, SessionVersion};
    use aster_forge_auth::tokens::{
        AuthTokenType, JwtAlgorithm, JwtDomain, JwtKey, JwtLeeway, JwtSigner, JwtVerifier,
        RandomIdSource, Restriction, TokenLifetime, TokenLifetimes,
    };
    use aster_forge_utils::time::SystemClock;
    use std::sync::Arc;

    pub fn run() {
        for algorithm in [
            JwtAlgorithm::Hs256,
            JwtAlgorithm::Hs384,
            JwtAlgorithm::Hs512,
        ] {
            let key = JwtKey::hmac([42; 64]).unwrap();
            let domain = JwtDomain::new("product", "local-web")
                .unwrap()
                .with_algorithm(algorithm);
            let clock = Arc::new(SystemClock);
            let signer = JwtSigner::new(
                key.clone(),
                domain.clone(),
                clock.clone(),
                Arc::new(RandomIdSource),
            );
            let verifier = JwtVerifier::new(key, domain, JwtLeeway::secs::<0>(), clock);
            let pair = signer
                .issue(
                    AccountPublicId::generate(),
                    SessionId::new("s").unwrap(),
                    SessionVersion::new(7),
                    Restriction::None,
                    TokenLifetimes {
                        access: TokenLifetime::secs::<60>(),
                        refresh: TokenLifetime::secs::<600>(),
                    },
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
