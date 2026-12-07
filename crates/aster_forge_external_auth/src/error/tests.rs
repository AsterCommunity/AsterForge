//! `Display` and `Debug` of the external auth errors: fixed text, never input or provider text.

use super::*;

#[test]
fn invalid_input_names_the_field_and_the_rule() {
    for (error, expected) in [
        (
            ExternalAuthError::invalid("client_id", ExternalAuthFieldProblem::Empty),
            "client_id must not be empty",
        ),
        (
            ExternalAuthError::invalid(
                "key",
                ExternalAuthFieldProblem::LengthOutOfRange {
                    min_bytes: 2,
                    max_bytes: 64,
                },
            ),
            "key must be 2 to 64 bytes",
        ),
        (
            ExternalAuthError::invalid("issuer_url", ExternalAuthFieldProblem::NotHttps),
            "issuer_url must use https, except on localhost",
        ),
        (
            ExternalAuthError::stored("pkce_verifier", ExternalAuthFieldProblem::Missing),
            "stored pkce_verifier is missing",
        ),
        (
            ExternalAuthError::stored(
                "options",
                ExternalAuthFieldProblem::NotJson { line: 1, column: 7 },
            ),
            "stored options is not valid JSON (line 1, column 7)",
        ),
    ] {
        assert_eq!(error.to_string(), expected);
    }
}

#[test]
fn a_url_problem_keeps_the_parser_reason_but_not_the_value() {
    let error = url::Url::parse("not a url https://secret.example/?token=canary")
        .expect_err("not an absolute URL");
    let error =
        ExternalAuthError::invalid("token_url", ExternalAuthFieldProblem::NotUrl(error.into()));
    assert_eq!(
        error.to_string(),
        "token_url must be an absolute URL (relative URL without a base)"
    );
    assert!(!format!("{error:?}").contains("canary"));
}

#[test]
fn registry_errors_name_kinds_and_protocols() {
    assert_eq!(
        ExternalAuthError::DriverNotRegistered {
            kind: ExternalAuthProviderKind::Qq
        }
        .to_string(),
        "no external auth provider driver is registered for qq"
    );
    assert_eq!(
        ExternalAuthError::DriverDescriptorMismatch {
            kind: ExternalAuthProviderKind::Oidc,
            described: ExternalAuthProviderKind::GenericOAuth2,
        }
        .to_string(),
        "the external auth provider driver for oidc describes generic_oauth2"
    );
}

/// A provider failure keeps the provider's reply and the raw error behind the never-log
/// accessors: `Display`, `Debug` and the error chain show only the step, status and code.
#[test]
fn provider_failure_keeps_reply_and_raw_error_out_of_display_debug_and_source() {
    let raw = std::io::Error::other("GET https://idp.example/token?access_token=canary-token");
    let failure = ProviderFailure::new(
        ProviderStep::TokenExchange,
        ProviderProblem::Status {
            status: 401,
            error_code: Some(OAuth2ErrorCode::parse("invalid_client")),
        },
    )
    .with_reply(ProviderReply::new(
        Some("invalid_client"),
        Some("client canary-secret\nis unknown"),
        Some("Basic realm=\"canary-realm\""),
    ))
    .with_raw(raw);
    let error = ExternalAuthError::from(failure);

    assert_eq!(
        error.to_string(),
        "the external auth provider token exchange failed: the provider answered HTTP 401 \
         (invalid_client)"
    );
    let debug = format!("{error:?}");
    assert!(!debug.contains("canary"), "{debug}");
    assert!(std::error::Error::source(&error).is_none());

    let ExternalAuthError::Provider(failure) = &error else {
        panic!("a provider failure: {error:?}");
    };
    assert!(!failure.step().is_discovery());
    let reply = failure.reply().expect("the reply is kept");
    assert_eq!(reply.description(), Some("client canary-secretis unknown"));
    assert_eq!(
        reply.www_authenticate(),
        Some("Basic realm=\"canary-realm\"")
    );
    assert!(!format!("{reply:?}").contains("canary"));
    assert!(
        failure
            .raw()
            .is_some_and(|raw| raw.to_string().contains("canary-token"))
    );
}

#[test]
fn provider_reply_is_cut_and_empty_parts_are_dropped() {
    let reply = ProviderReply::new(Some(" \u{7} "), Some(&"x".repeat(300)), None);
    assert_eq!(reply.error(), None);
    assert_eq!(reply.description().map(str::len), Some(128));
    assert!(!reply.is_empty());
    let failure = ProviderFailure::new(ProviderStep::Userinfo, ProviderProblem::InvalidResponse)
        .with_reply(ProviderReply::new(None, Some("  "), None));
    assert!(failure.reply().is_none(), "an empty reply is not kept");
}

#[test]
fn oauth2_error_codes_round_trip_and_unknown_codes_are_other() {
    for code in [
        OAuth2ErrorCode::InvalidRequest,
        OAuth2ErrorCode::InvalidClient,
        OAuth2ErrorCode::InvalidGrant,
        OAuth2ErrorCode::UnauthorizedClient,
        OAuth2ErrorCode::UnsupportedGrantType,
        OAuth2ErrorCode::InvalidScope,
        OAuth2ErrorCode::AccessDenied,
        OAuth2ErrorCode::ServerError,
        OAuth2ErrorCode::TemporarilyUnavailable,
    ] {
        assert_eq!(OAuth2ErrorCode::parse(code.as_str()), code);
    }
    assert_eq!(
        OAuth2ErrorCode::parse("canary-provider-code"),
        OAuth2ErrorCode::Other
    );
    assert_eq!(OAuth2ErrorCode::Other.to_string(), "other");
}

#[test]
fn discovery_steps_are_configuration_failures() {
    assert!(ProviderStep::Discovery.is_discovery());
    assert!(ProviderStep::Jwks.is_discovery());
    for step in [
        ProviderStep::TokenExchange,
        ProviderStep::IdToken,
        ProviderStep::Userinfo,
        ProviderStep::Emails,
        ProviderStep::OpenId,
    ] {
        assert!(!step.is_discovery());
    }
}
