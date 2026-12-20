use super::*;

const TENANT_ID: &str = "11111111-2222-3333-4444-555555555555";
const OTHER_TENANT_ID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

fn provider() -> ExternalAuthProviderConfig {
    ExternalAuthProviderConfig {
        id: 1,
        key: "microsoft".to_string(),
        provider_kind: ExternalAuthProviderKind::Microsoft,
        protocol: ExternalAuthProtocol::Oidc,
        options: crate::provider::ExternalAuthProviderOptions::default(),
        issuer_url: None,
        authorization_url: Some("https://ignored.example.com/auth".to_string()),
        token_url: Some("https://ignored.example.com/token".to_string()),
        userinfo_url: Some("https://ignored.example.com/userinfo".to_string()),
        client_id: "client-id".to_string(),
        client_secret: Some("secret".to_string()),
        scopes: String::new(),
        subject_claim: None,
        username_claim: None,
        display_name_claim: None,
        email_claim: None,
        email_verified_claim: Some("email_verified".to_string()),
        groups_claim: None,
        avatar_url_claim: Some("picture".to_string()),
        outbound_http_user_agent: None,
        #[cfg(any(feature = "oauth2", feature = "oidc"))]
        outbound_http_client: None,
    }
}

#[test]
fn microsoft_profile_overrides_force_email_unverified() {
    // Multi-tenant Entra tokens can carry attacker-controlled `email_verified: true`
    // claims; the override must strip them regardless of what the token said.
    let mut profile = ExternalAuthProfile {
        identity_namespace: format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0"),
        subject: "subject".to_string(),
        email: Some("user@example.com".to_string()),
        email_verification: crate::flow::EmailVerification::Verified,
        display_name: Some("User".to_string()),
        preferred_username: None,
        tenant: None,
        domain_owner_verified: false,
    };

    apply_microsoft_profile_overrides(&mut profile);

    assert_eq!(
        profile.email_verification,
        crate::flow::EmailVerification::Unverified
    );
    assert_eq!(profile.email.as_deref(), Some("user@example.com"));
}

#[test]
fn microsoft_config_uses_default_common_issuer_and_claims() {
    let config = microsoft_oidc_config(&provider()).unwrap();

    assert_eq!(config.provider_kind, ExternalAuthProviderKind::Microsoft);
    assert_eq!(config.protocol, ExternalAuthProtocol::Oidc);
    assert_eq!(
        config.issuer_url.as_deref(),
        Some("https://login.microsoftonline.com/common/v2.0")
    );
    assert_eq!(config.authorization_url, None);
    assert_eq!(config.token_url, None);
    assert_eq!(config.userinfo_url, None);
    assert_eq!(config.scopes, MICROSOFT_DEFAULT_SCOPES);
    assert_eq!(config.subject_claim.as_deref(), Some("sub"));
    assert_eq!(config.display_name_claim.as_deref(), Some("name"));
    assert_eq!(config.email_claim.as_deref(), Some("email"));
    assert_eq!(config.email_verified_claim, None);
    assert_eq!(config.avatar_url_claim, None);
}

#[test]
fn microsoft_config_canonicalizes_stored_tenant_options() {
    let mut provider = provider();
    provider.options.microsoft = Some(crate::provider::MicrosoftExternalAuthProviderOptions::new(
        "Organizations",
    ));

    let config = microsoft_oidc_config(&provider).unwrap();
    assert_eq!(
        config.issuer_url.as_deref(),
        Some("https://login.microsoftonline.com/organizations/v2.0")
    );
}

#[test]
fn microsoft_tenant_normalization_accepts_supported_tenants() {
    for tenant in ["common", "organizations", "consumers", TENANT_ID] {
        assert_eq!(
            normalize_microsoft_tenant_or_issuer_url(Some(tenant.to_string())).unwrap(),
            Some(format!("https://login.microsoftonline.com/{tenant}/v2.0"))
        );
    }
    assert_eq!(
        normalize_microsoft_tenant_or_issuer_url(Some(format!(
            "https://login.microsoftonline.com/{TENANT_ID}/v2.0/"
        )))
        .unwrap(),
        Some(format!(
            "https://login.microsoftonline.com/{TENANT_ID}/v2.0"
        ))
    );
    assert_eq!(
        normalize_microsoft_tenant_or_issuer_url(Some(" Organizations ".to_string())).unwrap(),
        Some("https://login.microsoftonline.com/organizations/v2.0".to_string())
    );
    assert_eq!(
        normalize_microsoft_tenant_or_issuer_url(Some(
            "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE".to_string()
        ))
        .unwrap(),
        Some(
            "https://login.microsoftonline.com/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/v2.0"
                .to_string()
        )
    );
    assert_eq!(
        normalize_microsoft_tenant_or_issuer_url(Some(
            "HTTPS://LOGIN.MICROSOFTONLINE.COM/Organizations/V2.0/".to_string()
        ))
        .unwrap(),
        Some("https://login.microsoftonline.com/organizations/v2.0".to_string())
    );
    assert_eq!(
        normalize_microsoft_tenant_or_issuer_url(Some("http://127.0.0.1:3000".to_string()))
            .unwrap(),
        Some("http://127.0.0.1:3000".to_string())
    );
}

#[test]
fn microsoft_tenant_input_normalization_canonicalizes_case() {
    for (input, expected) in [
        (None, MICROSOFT_DEFAULT_TENANT),
        (Some(""), MICROSOFT_DEFAULT_TENANT),
        (Some(" Organizations "), "organizations"),
        (Some("Consumers"), "consumers"),
        (
            Some("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"),
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        ),
        (
            Some("HTTPS://LOGIN.MICROSOFTONLINE.COM/Organizations/V2.0/"),
            "organizations",
        ),
        (
            Some("https://login.microsoftonline.com/AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE/v2.0"),
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        ),
    ] {
        assert_eq!(
            normalize_microsoft_tenant_input(input.map(str::to_string)).unwrap(),
            expected,
        );
    }
}

#[test]
fn microsoft_tenant_normalization_rejects_unsupported_tenants() {
    for tenant in [
        "tenant.example.com",
        "https://login.example.com/common/v2.0",
        "https://login.microsoftonline.com/common",
        "common/v2.0",
        "https://login.microsoftonline.com/common/v2.0/extra",
        "https://login.microsoftonline.com/common/v2.0?x=1",
        "https://login.microsoftonline.com/common/v2.0#fragment",
    ] {
        assert!(
            normalize_microsoft_tenant_or_issuer_url(Some(tenant.to_string())).is_err(),
            "{tenant} should be rejected"
        );
    }
}

#[test]
fn microsoft_config_rejects_invalid_issuer_instead_of_falling_back_to_common() {
    let mut provider = provider();
    provider.issuer_url = Some("https://login.example.com/common/v2.0".to_string());

    assert!(microsoft_oidc_config(&provider).is_err());
}

#[test]
fn microsoft_discovery_url_keeps_the_v2_metadata_path() {
    assert_eq!(
        microsoft_discovery_url("https://login.microsoftonline.com/common/v2.0")
            .unwrap()
            .as_str(),
        "https://login.microsoftonline.com/common/v2.0/.well-known/openid-configuration"
    );
    assert_eq!(
        microsoft_discovery_url(&format!(
            "https://login.microsoftonline.com/{TENANT_ID}/v2.0"
        ))
        .unwrap()
        .as_str(),
        format!(
            "https://login.microsoftonline.com/{TENANT_ID}/v2.0/.well-known/openid-configuration"
        )
    );
    assert_eq!(
        microsoft_discovery_url("http://127.0.0.1:3000/mock/tenant/v2.0")
            .unwrap()
            .as_str(),
        "http://127.0.0.1:3000/mock/tenant/v2.0/.well-known/openid-configuration"
    );
}

#[test]
fn microsoft_issuer_validation_accepts_multi_tenant_token_issuers() {
    for configured_tenant in ["common", "organizations"] {
        validate_microsoft_token_issuer(
            &format!("https://login.microsoftonline.com/{configured_tenant}/v2.0"),
            &format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0"),
            ProviderStep::IdToken,
        )
        .expect("multi-tenant issuer should accept concrete tenant token issuer");
    }
    for configured_tenant in ["common", "consumers"] {
        validate_microsoft_token_issuer(
            &format!("https://login.microsoftonline.com/{configured_tenant}/v2.0"),
            &format!("https://login.microsoftonline.com/{MICROSOFT_ACCOUNT_TENANT_ID}/v2.0"),
            ProviderStep::IdToken,
        )
        .expect("Microsoft Account tenant issuer should match consumer-capable aliases");
    }
    validate_microsoft_token_issuer(
        &format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0"),
        &format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0"),
        ProviderStep::IdToken,
    )
    .expect("specific tenant should accept exact issuer");
}

#[test]
fn microsoft_discovery_validation_accepts_multi_tenant_template_issuer() {
    for configured_tenant in ["common", "organizations", "consumers"] {
        validate_microsoft_discovery_issuer(
            &format!("https://login.microsoftonline.com/{configured_tenant}/v2.0"),
            "https://login.microsoftonline.com/{tenantid}/v2.0",
        )
        .expect("multi-tenant discovery should accept Microsoft template issuer");
    }
    validate_microsoft_discovery_issuer(
        &format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0"),
        &format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0"),
    )
    .expect("specific tenant discovery should accept exact issuer");
}

#[test]
fn microsoft_discovery_validation_rejects_template_for_specific_tenant() {
    let error = validate_microsoft_discovery_issuer(
        &format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0"),
        "https://login.microsoftonline.com/{tenantid}/v2.0",
    )
    .expect_err("specific tenant discovery should not accept template issuer");
    assert!(
        matches!(
            &error,
            ExternalAuthError::Provider(failure)
                if failure.step() == ProviderStep::Discovery
                    && failure.problem() == ProviderProblem::IssuerMismatch
        ),
        "{error:?}"
    );
}

#[test]
fn microsoft_issuer_validation_rejects_mismatches() {
    for (configured, token) in [
        (
            format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0"),
            format!("https://login.microsoftonline.com/{OTHER_TENANT_ID}/v2.0"),
        ),
        (
            "https://login.microsoftonline.com/organizations/v2.0".to_string(),
            format!("https://login.microsoftonline.com/{MICROSOFT_ACCOUNT_TENANT_ID}/v2.0"),
        ),
        (
            "https://login.microsoftonline.com/consumers/v2.0".to_string(),
            format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0"),
        ),
        (
            "https://login.microsoftonline.com/common/v2.0".to_string(),
            "https://login.example.com/11111111-2222-3333-4444-555555555555/v2.0".to_string(),
        ),
        (
            "http://127.0.0.1:3000".to_string(),
            "http://127.0.0.1:4000".to_string(),
        ),
    ] {
        let error = validate_microsoft_token_issuer(&configured, &token, ProviderStep::IdToken)
            .expect_err("the issuer is refused");
        assert!(
            matches!(
                &error,
                ExternalAuthError::Provider(failure)
                    if failure.step() == ProviderStep::IdToken
                        && matches!(
                            failure.problem(),
                            ProviderProblem::IssuerMismatch | ProviderProblem::UntrustedIssuer
                        )
            ),
            "{configured} should reject {token}: {error:?}"
        );
    }
}

fn single_tenant(tenant: &str) -> ExternalAuthProviderConfig {
    let mut provider = provider();
    provider.options.microsoft = Some(crate::provider::MicrosoftExternalAuthProviderOptions::new(
        tenant,
    ));
    provider
}

/// A trusted tenant (m5, O45): only a Microsoft provider configured with that one tenant; a
/// multi-tenant alias, another kind and another tenant are refused with the reason.
#[test]
fn a_trusted_tenant_is_the_configured_single_tenant() {
    let refused = |provider: &ExternalAuthProviderConfig, tenant: &str| match trusted_tenant(
        provider, tenant,
    ) {
        Err(ExternalAuthError::InvalidInput {
            field: "trusted_tenant",
            problem,
        }) => problem,
        other => panic!("refused, not {other:?}"),
    };
    let trusted = trusted_tenant(&single_tenant(TENANT_ID), &TENANT_ID.to_ascii_uppercase())
        .expect("the configured tenant");
    assert_eq!(trusted.as_str(), TENANT_ID);
    for alias in ["common", "organizations", "consumers", "not-a-tenant"] {
        assert_eq!(
            refused(&single_tenant(TENANT_ID), alias),
            ExternalAuthFieldProblem::NotSingleTenant,
            "{alias}"
        );
    }
    assert_eq!(
        refused(&single_tenant(OTHER_TENANT_ID), TENANT_ID),
        ExternalAuthFieldProblem::NotConfiguredTenant
    );
    for alias in ["common", "organizations"] {
        assert_eq!(
            refused(&single_tenant(alias), TENANT_ID),
            ExternalAuthFieldProblem::NotConfiguredTenant,
            "a multi-tenant provider: {alias}"
        );
    }
    let mut google = single_tenant(TENANT_ID);
    google.provider_kind = ExternalAuthProviderKind::Google;
    assert_eq!(
        refused(&google, TENANT_ID),
        ExternalAuthFieldProblem::NotSupported
    );
}

/// The tenant `token_tenant` reads from the compact `token`.
fn tenant_of(token: &str, issuer: &str) -> Option<MicrosoftTenantId> {
    verified_payload(token)
        .as_ref()
        .and_then(|payload| token_tenant(payload, issuer))
}

/// The tenant a verified token reports: its `tid`, only when its issuer is that tenant's.
#[test]
fn a_token_reports_the_tenant_that_issued_it() {
    use base64::Engine as _;
    let token = |claims: serde_json::Value| {
        let encode = |value: &serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
        };
        format!(
            "{}.{}.c2lnbmF0dXJl",
            encode(&serde_json::json!({ "alg": "RS256" })),
            encode(&claims)
        )
    };
    let issuer = format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0");
    assert_eq!(
        tenant_of(&token(serde_json::json!({ "tid": TENANT_ID })), &issuer)
            .map(|tenant| tenant.as_str().to_owned()),
        Some(TENANT_ID.to_owned())
    );
    assert_eq!(
        tenant_of(
            &token(serde_json::json!({ "tid": TENANT_ID.to_ascii_uppercase() })),
            &issuer
        )
        .map(|tenant| tenant.as_str().to_owned()),
        Some(TENANT_ID.to_owned()),
        "case"
    );
    assert_eq!(
        tenant_of(
            &token(serde_json::json!({ "tid": OTHER_TENANT_ID })),
            &issuer
        ),
        None,
        "another tenant's tid"
    );
    assert_eq!(
        tenant_of(&token(serde_json::json!({ "tid": "common" })), &issuer),
        None
    );
    assert_eq!(tenant_of(&token(serde_json::json!({})), &issuer), None);
    assert_eq!(
        tenant_of(
            &token(serde_json::json!({ "tid": TENANT_ID })),
            "https://login.microsoftonline.com/common/v2.0"
        ),
        None,
        "an issuer of no tenant"
    );
}

/// Only the tenant's own member with a domain the tenant verified vouches for the address: a B2B
/// guest (`idp` of another issuer, or `acct` 1) and a token without `xms_edov` `true` don't.
#[test]
fn only_a_member_with_a_verified_domain_vouches() {
    let issuer = format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0");
    let vouches = |claims: serde_json::Value| member_with_verified_domain(&claims, &issuer);
    assert!(vouches(serde_json::json!({ "xms_edov": true })), "a member");
    assert!(
        vouches(serde_json::json!({ "xms_edov": true, "acct": 0, "idp": issuer })),
        "a member, the claims explicit"
    );
    assert!(
        !vouches(serde_json::json!({ "xms_edov": true, "idp": "https://sts.windows.net/other/" })),
        "a guest homed in another tenant"
    );
    assert!(
        !vouches(serde_json::json!({ "xms_edov": true, "idp": "live.com" })),
        "a guest with a personal account"
    );
    assert!(
        !vouches(serde_json::json!({ "xms_edov": true, "acct": 1 })),
        "acct 1: a guest"
    );
    assert!(
        !vouches(serde_json::json!({ "xms_edov": false })),
        "not verified"
    );
    assert!(!vouches(serde_json::json!({})), "no xms_edov: fails closed");
    assert!(
        !vouches(serde_json::json!({ "xms_edov": "true" })),
        "only the boolean"
    );
}

/// A discovery body over the read limit is an invalid response and a body cut short a request
/// that did not complete, as for OIDC: both come from the one transport classification.
#[tokio::test]
async fn discovery_classifies_the_body_like_oidc() {
    use crate::provider::test_support::{
        INTERRUPTED_RESPONSE, OVERSIZED_RESPONSE, discovery_problem, loopback_provider, serve_once,
    };
    for (response, expected) in [
        (OVERSIZED_RESPONSE, ProviderProblem::InvalidResponse),
        (INTERRUPTED_RESPONSE, ProviderProblem::Request),
    ] {
        let mut provider = loopback_provider(format!("{}/tenant/v2.0", serve_once(response).await));
        provider.provider_kind = ExternalAuthProviderKind::Microsoft;
        let error = discover_microsoft_provider(&provider)
            .await
            .expect_err("discovery fails");
        assert_eq!(discovery_problem(&error), expected, "{error:?}");
    }
}

// --- The verified token's tenant and domain-owner proof (evidence 06 minor-3) ---------------
//
// Both come from the *verified* token's payload, read through openidconnect's `Display`
// (`{signing_input}.{signature}`, the compact form verified over) into `verified_payload`. If
// an openidconnect upgrade changes that serialization, the payload read finds nothing and the
// authority silently degrades (every sign-in loses its tenant and domain proof, fail-closed,
// with no log line). The tests below walk the real exchange against a loopback mock, so that
// change fails here instead of in production.

mod verified_payload_regression {
    #![expect(
        clippy::arithmetic_side_effects,
        reason = "test code: a panic fails the test"
    )]

    use std::collections::HashMap;
    use std::sync::Arc;

    use actix_web::{App, HttpResponse, HttpServer, web};
    use aster_forge_db::clock::{Clock, WaitBound};
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use openidconnect::PrivateSigningKey as _;
    use openidconnect::core::{CoreEdDsaPrivateSigningKey, CoreJwsSigningAlgorithm};
    use serde_json::json;

    use super::*;
    use crate::flow::ExternalAuthCallback;

    const REDIRECT_URI: &str = "http://127.0.0.1/callback";

    /// The mock's ID token fixture: the tenant ID it names and whether the domain-owner
    /// claim rides along.
    #[derive(Clone, Copy)]
    struct Fixture {
        tid: Option<&'static str>,
        domain_verified: bool,
    }

    /// The mock provider's Ed25519 signing key, whose public half is served as the JWKS.
    fn signing_key() -> CoreEdDsaPrivateSigningKey {
        // An Ed25519 PKCS #8 document is this prefix and the 32-byte seed.
        let mut der = vec![
            0x30, 0x2e, 2, 1, 0, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 4, 0x22, 4, 0x20,
        ];
        der.extend([1; 32]);
        let label = "PRIVATE KEY";
        let pem = format!(
            "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
            STANDARD.encode(der)
        );
        let kid = openidconnect::JsonWebKeyId::new("key".to_string());
        CoreEdDsaPrivateSigningKey::from_ed25519_pem(&pem, Some(kid)).unwrap()
    }

    /// A Microsoft-shaped ID token for the mock issuer, signed by the mock's key. The verifier
    /// reads the system clock, so the timestamps move with it.
    fn id_token(issuer: &str, fixture: Fixture) -> String {
        let now = Clock::new(Arc::new(aster_forge_utils::time::SystemClock))
            .now_unlocked(WaitBound::NoLock)
            .unwrap()
            .timestamp();
        let mut claims = json!({
            "iss": issuer,
            "sub": "subject",
            "aud": "client-id",
            "iat": now,
            "exp": now + 300,
            "nonce": "nonce",
        });
        let object = claims
            .as_object_mut()
            .expect("the claims literal above is an object");
        if let Some(tid) = fixture.tid {
            object.insert("tid".to_owned(), json!(tid));
        }
        if fixture.domain_verified {
            object.insert("xms_edov".to_owned(), json!(true));
        }
        let header = json!({ "alg": "EdDSA", "kid": "key" });
        let message = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let signature = signing_key()
            .sign(&CoreJwsSigningAlgorithm::EdDsa, message.as_bytes())
            .unwrap();
        format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature))
    }

    fn issuer_of(origin: &str, tenant: &str) -> String {
        format!("{origin}/{tenant}/v2.0")
    }

    #[expect(
        clippy::unused_async,
        reason = "actix-web 4 routes async handlers; this mock has nothing to await"
    )]
    async fn discovery(origin: web::Data<String>, path: web::Path<String>) -> HttpResponse {
        let issuer = issuer_of(origin.get_ref(), &path.into_inner());
        HttpResponse::Ok().json(json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "jwks_uri": format!("{issuer}/jwks"),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["EdDSA"],
        }))
    }

    #[expect(
        clippy::unused_async,
        reason = "actix-web 4 routes async handlers; this mock has nothing to await"
    )]
    async fn jwks() -> HttpResponse {
        HttpResponse::Ok().json(json!({ "keys": [signing_key().as_verification_key()] }))
    }

    #[expect(
        clippy::unused_async,
        reason = "actix-web 4 routes async handlers; this mock has nothing to await"
    )]
    async fn token(
        fixture: web::Data<Fixture>,
        origin: web::Data<String>,
        path: web::Path<String>,
        form: web::Form<HashMap<String, String>>,
    ) -> HttpResponse {
        let field = |name: &str| form.get(name).map(String::as_str);
        assert_eq!(field("grant_type"), Some("authorization_code"));
        assert_eq!(field("code"), Some("canary-code"));
        assert_eq!(field("code_verifier"), Some("canary-verifier"));
        assert_eq!(field("redirect_uri"), Some(REDIRECT_URI));
        let issuer = issuer_of(origin.get_ref(), &path.into_inner());
        HttpResponse::Ok().json(json!({
            "access_token": "canary-token",
            "token_type": "Bearer",
            "id_token": id_token(&issuer, *fixture.into_inner()),
        }))
    }

    /// Serves discovery, JWKS and the token endpoint under a loopback issuer shaped like a
    /// Microsoft tenant URL; the Microsoft driver accepts loopback issuers exactly as
    /// configured.
    async fn serve_mock(fixture: Fixture) -> (String, actix_web::dev::ServerHandle) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server_origin = origin.clone();
        let server = HttpServer::new(move || {
            App::new()
                .app_data(web::Data::new(fixture))
                .app_data(web::Data::new(server_origin.clone()))
                .service(
                    web::scope("/{tenant}/v2.0")
                        .route(
                            "/.well-known/openid-configuration",
                            web::get().to(discovery),
                        )
                        .route("/jwks", web::get().to(jwks))
                        .route("/token", web::post().to(token)),
                )
        })
        .workers(1)
        .listen(listener)
        .unwrap()
        .run();
        let handle = server.handle();
        tokio::spawn(server);
        (origin, handle)
    }

    /// The real exchange path, discovery through verified payload, against the mock. Returns
    /// the profile and the issuer the mock served, for the namespace comparison.
    async fn exchange_with_mock(fixture: Fixture) -> (crate::flow::ExternalAuthProfile, String) {
        let (origin, handle) = serve_mock(fixture).await;
        let issuer = format!("{origin}/{TENANT_ID}/v2.0");
        let mut provider = provider();
        provider.issuer_url = Some(issuer.clone());
        let callback = ExternalAuthCallback {
            code: "canary-code".to_string(),
            nonce: Some("nonce".to_string()),
            pkce_verifier: Some("canary-verifier".to_string()),
            redirect_uri: REDIRECT_URI.to_string(),
        };
        let result =
            exchange_microsoft_callback(&microsoft_oidc_config(&provider).unwrap(), callback).await;
        handle.stop(true).await;
        (result.expect("the mock exchange should succeed"), issuer)
    }

    #[tokio::test]
    async fn the_verified_token_yields_its_tenant_and_domain_owner_proof() {
        let (profile, issuer) = exchange_with_mock(Fixture {
            tid: Some(TENANT_ID),
            domain_verified: true,
        })
        .await;
        assert_eq!(profile.subject, "subject");
        assert_eq!(
            profile.identity_namespace, issuer,
            "the namespace is the issuer the mock served"
        );
        assert_eq!(
            profile.tenant.as_ref().map(MicrosoftTenantId::as_str),
            Some(TENANT_ID),
            "the tenant comes from the payload's tid through openidconnect's Display"
        );
        assert!(profile.domain_owner_verified);
    }

    #[tokio::test]
    async fn without_xms_edov_the_domain_stays_unverified() {
        let (profile, _issuer) = exchange_with_mock(Fixture {
            tid: Some(TENANT_ID),
            domain_verified: false,
        })
        .await;
        assert_eq!(
            profile.tenant.as_ref().map(MicrosoftTenantId::as_str),
            Some(TENANT_ID)
        );
        assert!(!profile.domain_owner_verified, "absent fails closed");
    }

    #[tokio::test]
    async fn a_foreign_tenant_reports_no_tenant() {
        let (profile, _issuer) = exchange_with_mock(Fixture {
            tid: Some(OTHER_TENANT_ID),
            domain_verified: true,
        })
        .await;
        assert_eq!(
            profile.tenant, None,
            "a tid that is not the issuer's tenant is refused"
        );
        // The domain proof reads the payload without the tenant check; authority needs both
        // (the products' trusted-tenant policy), so it stays closed.
        assert!(profile.domain_owner_verified);
    }
}
