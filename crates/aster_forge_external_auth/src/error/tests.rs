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
            ExternalAuthError::invalid("icon_url", ExternalAuthFieldProblem::NotPathOrHttpUrl),
            "icon_url must be a root-relative path or an http or https URL",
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
        OAuth2ErrorCode::InvalidToken,
        OAuth2ErrorCode::InsufficientScope,
    ] {
        assert_eq!(OAuth2ErrorCode::parse(code.as_str()), code);
    }
    // Providers' own codes are their drivers' to read, never the RFC parser's.
    for code in [
        "canary-provider-code",
        "incorrect_client_credentials",
        "redirect_uri_mismatch",
        "invalid_resource",
        "100009",
    ] {
        assert_eq!(
            OAuth2ErrorCode::parse(code),
            OAuth2ErrorCode::Other,
            "{code}"
        );
    }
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

/// The error code decides before the status; the status decides only without a known code.
#[test]
fn provider_failures_are_classified_by_who_has_to_act() {
    use OAuth2ErrorCode as Code;
    use ProviderFailureClass::{Invalid, Refused, Unavailable};
    use ProviderStep::{Discovery, IdToken, Jwks, TokenExchange, Userinfo};

    let status = |status, error_code| ProviderProblem::Status { status, error_code };
    let refused = |error_code| ProviderProblem::Refused { error_code };
    let misconfigured = |status, code| ProviderProblem::Misconfigured { status, code };
    let mut cases = vec![
        (Discovery, ProviderProblem::Request, Unavailable),
        (TokenExchange, ProviderProblem::Request, Unavailable),
        (Jwks, status(503, None), Unavailable),
        (Userinfo, status(429, Some(Code::Other)), Unavailable),
        (TokenExchange, status(408, None), Unavailable),
        (TokenExchange, status(500, Some(Code::Other)), Unavailable),
        (TokenExchange, refused(Some(Code::ServerError)), Unavailable),
        (TokenExchange, refused(None), Refused),
        (TokenExchange, refused(Some(Code::Other)), Refused),
        (TokenExchange, status(400, Some(Code::Other)), Refused),
        (IdToken, ProviderProblem::IdTokenRejected, Refused),
        (IdToken, ProviderProblem::IssuerMismatch, Refused),
        (IdToken, ProviderProblem::UntrustedIssuer, Refused),
        (
            Userinfo,
            ProviderProblem::InvalidClaim { claim: "email" },
            Refused,
        ),
        (
            ProviderStep::OpenId,
            ProviderProblem::ClientIdMismatch,
            Refused,
        ),
        // A discovery failure is never the user's.
        (Discovery, ProviderProblem::IssuerMismatch, Invalid),
        (Discovery, status(500, Some(Code::InvalidRequest)), Invalid),
        (Jwks, status(404, None), Invalid),
        (TokenExchange, status(307, None), Invalid),
        (TokenExchange, status(400, None), Invalid),
        (TokenExchange, refused(Some(Code::InvalidClient)), Invalid),
        // A provider's own judgement: its configuration is wrong, or it limits the rate.
        (TokenExchange, misconfigured(None, None), Invalid),
        (
            TokenExchange,
            misconfigured(Some(400), Some("invalid_request")),
            Invalid,
        ),
        (
            ProviderStep::OpenId,
            misconfigured(None, Some("100009")),
            Invalid,
        ),
        (Discovery, misconfigured(Some(503), None), Invalid),
        (
            Userinfo,
            ProviderProblem::RateLimited { status: 403 },
            Unavailable,
        ),
        (
            Discovery,
            ProviderProblem::RateLimited { status: 403 },
            Unavailable,
        ),
        (TokenExchange, ProviderProblem::InvalidResponse, Invalid),
        (
            TokenExchange,
            ProviderProblem::UnsupportedTokenType,
            Invalid,
        ),
        (
            TokenExchange,
            ProviderProblem::MissingField { field: "id_token" },
            Invalid,
        ),
    ];
    // Every known code has one class, whatever the status.
    for (code, class) in [
        (Code::InvalidGrant, Refused),
        (Code::AccessDenied, Refused),
        (Code::InvalidRequest, Refused),
        (Code::InvalidToken, Refused),
        (Code::InvalidClient, Invalid),
        (Code::UnauthorizedClient, Invalid),
        (Code::UnsupportedGrantType, Invalid),
        (Code::InvalidScope, Invalid),
        (Code::InsufficientScope, Invalid),
        (Code::ServerError, Unavailable),
        (Code::TemporarilyUnavailable, Unavailable),
    ] {
        for http in [400, 401, 429, 500, 503] {
            cases.push((TokenExchange, status(http, Some(code)), class));
        }
    }
    for (step, problem, class) in cases {
        let failure = ProviderFailure::new(step, problem);
        assert_eq!(failure.class(), class, "{step:?} {problem:?}");
    }
}

/// A provider's own code is from the fixed set its driver matched, so it is shown and logged.
#[test]
fn provider_judgements_display_their_status_and_code() {
    for (problem, text) in [
        (
            ProviderProblem::Misconfigured {
                status: Some(400),
                code: Some("invalid_request"),
            },
            "the provider reports a wrong client configuration with HTTP 400 (invalid_request)",
        ),
        (
            ProviderProblem::Misconfigured {
                status: None,
                code: Some("100009"),
            },
            "the provider reports a wrong client configuration (100009)",
        ),
        (
            ProviderProblem::Misconfigured {
                status: None,
                code: None,
            },
            "the provider reports a wrong client configuration",
        ),
        (
            ProviderProblem::RateLimited { status: 403 },
            "the provider rate-limited the request (HTTP 403)",
        ),
    ] {
        assert_eq!(problem.to_string(), text);
    }
}
