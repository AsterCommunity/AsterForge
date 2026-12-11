//! The redacting `Debug` of the values a sign-in passes around (#294).

use super::{
    EmailVerification, ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile,
};

fn assert_hidden(debug: &str) {
    assert!(!debug.to_ascii_lowercase().contains("canary"), "{debug}");
}

#[test]
fn authorization_start_hides_every_value() {
    let start = ExternalAuthAuthorizationStart {
        authorization_url: "https://idp.example.com/authorize?state=canary-state".into(),
        state: "canary-state".into(),
        nonce: Some("canary-nonce".into()),
        pkce_verifier: None,
    };
    let debug = format!("{start:?}");
    assert_hidden(&debug);
    assert_eq!(
        debug,
        "ExternalAuthAuthorizationStart { authorization_url: \"<redacted>\", state: \"<redacted>\", \
         nonce: Some(\"<redacted>\"), pkce_verifier: None }"
    );
}

#[test]
fn callback_hides_the_code_and_the_flow_values() {
    let callback = ExternalAuthCallback {
        code: "canary-code".into(),
        nonce: None,
        pkce_verifier: Some("canary-verifier".into()),
        redirect_uri: "https://canary.example.com/callback".into(),
    };
    let debug = format!("{callback:?}");
    assert_hidden(&debug);
    assert!(
        debug.contains("pkce_verifier: Some(\"<redacted>\")"),
        "{debug}"
    );
    assert!(debug.contains("nonce: None"), "{debug}");
}

#[test]
fn profile_shows_only_the_namespace_and_presence() {
    let profile = ExternalAuthProfile {
        identity_namespace: "https://idp.example.com".into(),
        subject: "canary-subject".into(),
        email: Some("canary@example.com".into()),
        email_verification: EmailVerification::Verified,
        display_name: Some("Canary Person".into()),
        preferred_username: None,
        tenant: None,
        domain_owner_verified: false,
    };
    let debug = format!("{profile:?}");
    assert_hidden(&debug);
    assert!(debug.contains("https://idp.example.com"), "{debug}");
    assert!(debug.contains("email_verification: Verified"), "{debug}");
    assert!(debug.contains("preferred_username: None"), "{debug}");
}
