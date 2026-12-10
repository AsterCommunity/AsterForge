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
        email_verified: true,
        display_name: Some("User".to_string()),
        preferred_username: None,
        claim_id: None,
        tenant: None,
    };

    apply_microsoft_profile_overrides(&mut profile);

    assert!(!profile.email_verified);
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

/// The claim id `entra_claim_id` reads from `token` (compact, its issuer `issuer`), as the
/// exchange calls it.
fn claim_of(
    provider: &ExternalAuthProviderConfig,
    token: &str,
    issuer: &str,
) -> Result<Option<ExternalId>> {
    let payload = verified_payload(token);
    let tenant = payload
        .as_ref()
        .and_then(|payload| token_tenant(payload, issuer));
    entra_claim_id(provider, payload.as_ref(), tenant.as_ref(), issuer)
}

/// The tenant `token_tenant` reads from `token`.
fn tenant_of(token: &str, issuer: &str) -> Option<MicrosoftTenantId> {
    verified_payload(token)
        .as_ref()
        .and_then(|payload| token_tenant(payload, issuer))
}

/// A compact token whose payload is `claims` (the signature part is a placeholder: the exchange
/// checks it before `entra_claim_id` reads the payload).
fn token(claims: &serde_json::Value) -> String {
    use base64::Engine as _;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("eyJhbGciOiJSUzI1NiJ9.{payload}.signature")
}

fn single_tenant(tenant: &str) -> ExternalAuthProviderConfig {
    let mut provider = provider();
    provider.options.microsoft = Some(crate::provider::MicrosoftExternalAuthProviderOptions::new(
        tenant,
    ));
    provider
}

/// The Entra object id claims only in a single tenant, and only from a token of that tenant;
/// `sub` stays the identity key.
#[test]
fn entra_object_ids_claim_in_one_tenant() {
    let issuer = format!("https://login.microsoftonline.com/{TENANT_ID}/v2.0");
    let own = token(&serde_json::json!({ "oid": "ABC-1", "tid": TENANT_ID }));
    assert_eq!(
        claim_of(&single_tenant(TENANT_ID), &own, &issuer).expect("claim"),
        Some(ExternalId {
            kind: IdKind::EntraOid,
            issuer: issuer.clone(),
            id: "abc-1".to_owned(),
        })
    );
    let other = token(&serde_json::json!({ "oid": "abc-1", "tid": OTHER_TENANT_ID }));
    assert_eq!(
        claim_of(&single_tenant(TENANT_ID), &other, &issuer).expect("claim"),
        None
    );
    let no_oid = token(&serde_json::json!({ "tid": TENANT_ID }));
    assert_eq!(
        claim_of(&single_tenant(TENANT_ID), &no_oid, &issuer).expect("claim"),
        None
    );
    assert_eq!(
        claim_of(&single_tenant(TENANT_ID), "not-a-token", &issuer).expect("claim"),
        None
    );
    assert_eq!(
        claim_of(&provider(), &own, &issuer).expect("claim"),
        None,
        "multi-tenant (`common`): no claims"
    );
    assert_eq!(
        claim_source(&single_tenant(TENANT_ID)).expect("source"),
        Some(crate::flow::ClaimSource {
            kind: IdKind::EntraOid,
            issuer,
        })
    );
    assert_eq!(claim_source(&provider()).expect("source"), None);
}

/// `entra_claim_id` reads the payload of `IdToken`'s `Display`: openidconnect emits the
/// compact form the token was parsed (and verified) from, unchanged (N7). Pinned here, so an
/// upgrade that re-encodes the payload fails.
#[test]
fn a_verified_token_displays_as_it_was_received() {
    use base64::Engine as _;
    let encode = |value: &serde_json::Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
    };
    // Members in an order and spacing a re-encoding would not keep.
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        r#"{"sub":"s","iss":"https://login.microsoftonline.com/t/v2.0", "aud":"c","exp":4102444800,"iat":1700000000,"oid":"o"}"#,
    );
    let compact = format!(
        "{}.{payload}.c2lnbmF0dXJl",
        encode(&serde_json::json!({ "alg": "RS256" }))
    );
    let token: openidconnect::core::CoreIdToken =
        serde_json::from_value(serde_json::Value::String(compact.clone())).expect("a token");
    assert_eq!(token.to_string(), compact);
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
