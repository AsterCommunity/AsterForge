//! What the ID token's verification claim makes of a profile: the standard `email_verified`
//! claim, or the provider's `email_verified_claim` override, and only an explicit `true` is
//! [`EmailVerification::Verified`].

use chrono::{DateTime, TimeDelta};
use openidconnect::core::CoreGenderClaim;
use openidconnect::{
    Audience, EndUserEmail, IdTokenClaims, IssuerUrl, StandardClaims, SubjectIdentifier,
};
use std::collections::BTreeMap;

use super::{OidcAdditionalClaims, OidcIdTokenClaims, profile_from_id_token};
use crate::flow::EmailVerification;
use crate::provider::{ExternalAuthProtocol, ExternalAuthProviderConfig, ExternalAuthProviderKind};

fn provider() -> ExternalAuthProviderConfig {
    ExternalAuthProviderConfig {
        id: 1,
        key: "oidc".to_string(),
        provider_kind: ExternalAuthProviderKind::Oidc,
        protocol: ExternalAuthProtocol::Oidc,
        options: crate::provider::ExternalAuthProviderOptions::default(),
        issuer_url: Some("https://idp.example".to_string()),
        authorization_url: None,
        token_url: None,
        userinfo_url: None,
        client_id: "client".to_string(),
        client_secret: None,
        scopes: "openid email profile".to_string(),
        subject_claim: None,
        username_claim: None,
        display_name_claim: None,
        email_claim: None,
        email_verified_claim: None,
        groups_claim: None,
        avatar_url_claim: None,
        outbound_http_user_agent: None,
        #[cfg(any(feature = "oauth2", feature = "oidc"))]
        outbound_http_client: None,
    }
}

fn claims_with(
    standard_email_verified: Option<bool>,
    additional: impl IntoIterator<Item = (&'static str, serde_json::Value)>,
) -> OidcIdTokenClaims {
    let standard =
        StandardClaims::<CoreGenderClaim>::new(SubjectIdentifier::new("subject-1".to_owned()))
            .set_email(Some(EndUserEmail::new("alice@example.com".to_owned())))
            .set_email_verified(standard_email_verified);
    let issued = DateTime::UNIX_EPOCH;
    let additional = OidcAdditionalClaims(
        additional
            .into_iter()
            .map(|(claim, value)| (claim.to_owned(), value))
            .collect::<BTreeMap<_, _>>(),
    );
    IdTokenClaims::new(
        IssuerUrl::new("https://idp.example".to_owned()).unwrap(),
        vec![Audience::new("client".to_owned())],
        issued.checked_add_signed(TimeDelta::minutes(5)).unwrap(),
        issued,
        standard,
        additional,
    )
}

fn claims(email_verified: Option<bool>) -> OidcIdTokenClaims {
    claims_with(email_verified, [])
}

#[test]
fn only_an_explicit_true_claim_is_verified() {
    for (claim, expected) in [
        (Some(true), EmailVerification::Verified),
        (Some(false), EmailVerification::Unverified),
        (None, EmailVerification::Unverified),
    ] {
        let profile = profile_from_id_token(&provider(), &claims(claim)).unwrap();
        assert_eq!(
            profile.email_verification, expected,
            "email_verified {claim:?}"
        );
        assert_eq!(profile.email.as_deref(), Some("alice@example.com"));
    }
}

#[test]
fn a_configured_claim_replaces_the_standard_one() {
    let mut provider = provider();
    provider.email_verified_claim = Some("mail_verified".to_string());
    for (standard, additional, expected) in [
        (
            Some(false),
            vec![("mail_verified", serde_json::Value::Bool(true))],
            EmailVerification::Verified,
        ),
        (
            Some(true),
            vec![("mail_verified", serde_json::Value::Bool(false))],
            EmailVerification::Unverified,
        ),
        (Some(true), vec![], EmailVerification::Unverified),
        (
            Some(false),
            vec![(
                "mail_verified",
                serde_json::Value::String("yes".to_string()),
            )],
            EmailVerification::Unverified,
        ),
    ] {
        let profile = profile_from_id_token(&provider, &claims_with(standard, additional))
            .expect("profile should parse");
        assert_eq!(
            profile.email_verification, expected,
            "standard {standard:?}, override {expected:?}"
        );
    }
}

#[test]
fn a_configured_claim_reads_dotted_paths_and_json_pointers() {
    for claim in ["attrs.verified", "/attrs/verified"] {
        let mut provider = provider();
        provider.email_verified_claim = Some(claim.to_string());
        let claims = claims_with(
            Some(false),
            [(
                "attrs",
                serde_json::json!({ "verified": true, "note": "nested" }),
            )],
        );
        let profile = profile_from_id_token(&provider, &claims).expect("profile should parse");
        assert_eq!(
            profile.email_verification,
            EmailVerification::Verified,
            "claim {claim}"
        );
    }
}

#[test]
fn the_standard_claim_name_still_reads_the_standard_claim() {
    let mut provider = provider();
    provider.email_verified_claim = Some("email_verified".to_string());
    for (standard, expected) in [
        (Some(true), EmailVerification::Verified),
        (Some(false), EmailVerification::Unverified),
        (None, EmailVerification::Unverified),
    ] {
        let profile = profile_from_id_token(&provider, &claims(standard)).unwrap();
        assert_eq!(
            profile.email_verification, expected,
            "email_verified {standard:?}"
        );
    }
}

#[test]
fn the_custom_claim_accepts_a_true_string_like_oauth2() {
    let mut provider = provider();
    provider.email_verified_claim = Some("mail_verified".to_string());
    let claims = claims_with(
        None,
        [(
            "mail_verified",
            serde_json::Value::String("TRUE".to_string()),
        )],
    );
    let profile = profile_from_id_token(&provider, &claims).unwrap();
    assert_eq!(profile.email_verification, EmailVerification::Verified);
}
