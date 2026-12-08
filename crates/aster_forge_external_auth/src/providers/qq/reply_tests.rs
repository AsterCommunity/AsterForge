//! QQ Connect's replies: errors arrive with HTTP 200 and a numeric code.

use super::*;
use crate::ProviderFailureClass::{self, Invalid, Refused, Unavailable};
use crate::providers::test_support::{http_builder, serve_once};

/// Runs `step` against a server that answers with HTTP 200 and `body`, as QQ does (its JSON has
/// the content type `text/html`).
async fn run(step: ProviderStep, body: &str) -> Result<String> {
    let url = serve_once(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html;charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
    .await;
    let mut provider = crate::registry::tests_for_transport_config();
    provider.provider_kind = ExternalAuthProviderKind::Qq;
    provider.token_url = Some(format!("{url}/token"));
    provider.userinfo_url = Some(format!("{url}/user"));
    let client = http_builder().no_proxy().build().unwrap();
    match step {
        ProviderStep::TokenExchange => {
            exchange_qq_code_for_token(
                &client,
                &provider,
                "code",
                "http://localhost/callback",
                "verifier",
            )
            .await
        }
        ProviderStep::OpenId => fetch_qq_openid(&client, &provider, "token").await,
        ProviderStep::Userinfo => fetch_qq_userinfo(&client, &provider, "token", "openid")
            .await
            .map(|userinfo| userinfo.nickname.unwrap_or_default()),
        other => panic!("not a QQ step: {other:?}"),
    }
}

fn failure(result: Result<String>) -> ProviderFailure {
    match result {
        Err(ExternalAuthError::Provider(failure)) => failure,
        other => panic!("expected a provider failure: {other:?}"),
    }
}

#[tokio::test]
async fn success_replies_are_read() {
    for (step, body, expected) in [
        (
            ProviderStep::TokenExchange,
            r#"{"access_token":"token","expires_in":"7776000","error":0}"#,
            "token",
        ),
        (
            ProviderStep::OpenId,
            r#"{"client_id":"client-id","openid":"openid"}"#,
            "openid",
        ),
        (
            ProviderStep::Userinfo,
            r#"{"ret":0,"msg":"","nickname":"nick"}"#,
            "nick",
        ),
    ] {
        assert_eq!(run(step, body).await.unwrap(), expected);
    }
}

#[tokio::test]
async fn error_replies_are_classified_by_code_at_every_step() {
    let cases: [(&str, ProviderFailureClass); 12] = [
        // A bad code, as graph.qq.com answers it.
        ("100005", Refused),
        ("100013", Refused),
        ("100020", Refused),
        ("100030", Refused),
        ("100067", Refused),
        ("100032", Unavailable),
        ("110405", Unavailable),
        ("110504", Unavailable),
        // A wrong client secret, a wrong callback address, and codes the table does not explain.
        ("100009", Invalid),
        ("100010", Invalid),
        ("100019", Invalid),
        ("-22", Invalid),
    ];
    for (code, class) in cases {
        for (step, body) in [
            (
                ProviderStep::TokenExchange,
                format!(r#"{{"error":{code},"error_description":"canary"}}"#),
            ),
            (
                ProviderStep::TokenExchange,
                format!(r#"{{"error":"{code}","error_description":"canary"}}"#),
            ),
            (
                ProviderStep::OpenId,
                format!(r#"{{"error":{code},"error_description":"canary"}}"#),
            ),
            (
                ProviderStep::Userinfo,
                format!(r#"{{"ret":{code},"msg":"canary"}}"#),
            ),
        ] {
            let failure = failure(run(step, &body).await);
            assert_eq!(failure.step(), step);
            assert_eq!(failure.class(), class, "{step:?} {body}");
            let reply = failure.reply().expect("the reply is kept");
            assert_eq!(
                (reply.error(), reply.description()),
                (Some(code), Some("canary"))
            );
            assert!(!format!("{failure} {failure:?}").contains("canary"));
        }
    }
}

#[tokio::test]
async fn replies_without_a_code_are_never_the_users_fault() {
    let missing = ProviderProblem::MissingField {
        field: "access_token",
    };
    let configuration = ProviderProblem::Refused {
        error_code: Some(OAuth2ErrorCode::Configuration),
    };
    for (body, problem) in [
        ("{}", missing),
        (r#"{"error":0}"#, missing),
        (r#"{"msg":"text only"}"#, configuration),
        (r#"{"error":"unknown_code"}"#, configuration),
        ("<html>", ProviderProblem::InvalidResponse),
    ] {
        let failure = failure(run(ProviderStep::TokenExchange, body).await);
        assert_eq!((failure.problem(), failure.class()), (problem, Invalid));
    }
}
