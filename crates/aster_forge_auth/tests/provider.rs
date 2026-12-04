//! The JWT crypto provider needs no installation (RFC 0003, rule 5): jsonwebtoken picks the one
//! backend this crate compiled in. Each scenario runs in a fresh process, since jsonwebtoken's
//! process default can be set only once.

use aster_forge_auth::{
    AccountPublicId, AuthTokenType, JwtAlgorithm, JwtKey, JwtPolicy, JwtSigner, JwtVerifier,
    Restriction, SessionId, SessionVersion,
};
use std::process::Command;

const SCENARIO: &str = "ASTER_AUTH_PROVIDER_SCENARIO";

#[test]
fn tokens_work_without_installing_a_provider() {
    for scenario in [
        "nothing-installed",
        "upstream-used-first",
        "product-installed-it",
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "provider_child", "--ignored", "--nocapture"])
            .env(SCENARIO, scenario)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{scenario}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
#[ignore = "invoked in fresh processes by tokens_work_without_installing_a_provider"]
fn provider_child() {
    match std::env::var(SCENARIO).unwrap().as_str() {
        // Forge signs and verifies first: jsonwebtoken chooses the compiled backend itself.
        "nothing-installed" => {}
        // Another part of the product used jsonwebtoken first, which made the same choice.
        "upstream-used-first" => {
            jsonwebtoken::encode(
                &jsonwebtoken::Header::default(),
                &serde_json::json!({"sub": "upstream-first"}),
                &jsonwebtoken::EncodingKey::from_secret(&[42; 32]).unwrap(),
            )
            .unwrap();
        }
        // A product that still installs the compiled backend itself changes nothing.
        "product-installed-it" => {
            #[cfg(feature = "aws-lc-rs")]
            let provider = &jsonwebtoken::crypto::aws_lc::DEFAULT_PROVIDER;
            #[cfg(feature = "rust-crypto")]
            let provider = &jsonwebtoken::crypto::rust_crypto::DEFAULT_PROVIDER;
            provider.install_default().unwrap();
        }
        _ => panic!("unknown provider test scenario"),
    }
    for algorithm in [
        JwtAlgorithm::Hs256,
        JwtAlgorithm::Hs384,
        JwtAlgorithm::Hs512,
    ] {
        let key = JwtKey::hmac([42; 64]).unwrap();
        let policy = JwtPolicy::new("product", "local-web", 60, 600)
            .unwrap()
            .with_algorithm(algorithm);
        let signer = JwtSigner::with_system_clock(key.clone(), policy.clone());
        let verifier = JwtVerifier::with_system_clock(key, policy);
        let account = AccountPublicId::generate();
        let pair = signer
            .issue(
                account,
                SessionId::new("session-1").unwrap(),
                SessionVersion::new(1),
                Restriction::None,
            )
            .unwrap();
        for (token, kind) in [
            (&pair.access_token, AuthTokenType::Access),
            (&pair.refresh_token, AuthTokenType::Refresh),
        ] {
            assert_eq!(
                verifier.verify(token, kind).unwrap().claims().sub,
                account,
                "{algorithm:?} {kind:?}"
            );
        }
    }
}
