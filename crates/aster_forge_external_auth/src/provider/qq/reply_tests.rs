//! QQ Connect's replies: errors arrive with HTTP 200 and a numeric code.
#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;
use crate::ProviderFailure;
use crate::ProviderFailureClass::{self, Invalid, Refused, Unavailable};
use crate::provider::test_support::{http_builder, serve_once};

/// Runs `step` against a server that answers with HTTP 200 and `body`, as QQ does (its JSON has
/// the content type `text/html`).
async fn run(step: ProviderStep, body: &str) -> Result<String> {
    let url = serve_once(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html;charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
    .await;
    let mut provider = crate::provider::test_support::tests_for_transport_config();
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

/// The codes QQ Connect's table ties to the user's grant (`Refused`) or to load, a rate limit or
/// an internal error (`Unavailable`), written out from the table itself: every other code the
/// driver lists is the configuration (`Invalid`).
const QQ_USER_AND_OUTAGE_CODES: [(&str, ProviderFailureClass); 15] = [
    // The code is missing, used, expired or not valid.
    ("100005", Refused),
    ("100020", Refused),
    ("100067", Refused),
    ("100068", Refused),
    // The access token was revoked, expired, withdrawn or not accepted; the user is not signed
    // in, or changed the password.
    ("100013", Refused),
    ("100014", Refused),
    ("100015", Refused),
    ("100016", Refused),
    ("100035", Refused),
    ("100045", Refused),
    // The user did not authorize the API.
    ("100030", Refused),
    // Overloaded, the application's rate limit, sign-in limited for now, an internal error.
    ("100032", Unavailable),
    ("100062", Unavailable),
    ("110405", Unavailable),
    ("110504", Unavailable),
];

/// The class `code` has by this test's own reading of the table.
fn expected_class(code: &str) -> ProviderFailureClass {
    QQ_USER_AND_OUTAGE_CODES
        .iter()
        .find(|(listed, _)| *listed == code)
        .map_or(Invalid, |(_, class)| *class)
}

/// The driver's table and this test's list agree: a code cannot be classified in one place and
/// missing from the other.
#[test]
fn the_driver_lists_every_user_and_outage_code() {
    for (code, _) in QQ_USER_AND_OUTAGE_CODES {
        assert!(
            QQ_CODES.iter().any(|(listed, _)| *listed == code),
            "{code} is not in QQ_CODES"
        );
    }
    let mut codes: Vec<_> = QQ_CODES.iter().map(|(code, _)| *code).collect();
    let listed = codes.len();
    codes.sort_unstable();
    codes.dedup();
    assert_eq!(codes.len(), listed, "QQ_CODES lists a code twice");
}

/// Every code of the table, at every step, through the driver: its class, its reply, and the
/// configuration codes as the loggable `Misconfigured` code. A code the table does not list is
/// the configuration too, without a code.
#[tokio::test]
async fn error_replies_are_classified_by_code_at_every_step() {
    let unlisted = ["-22", "999999"];
    let codes = QQ_CODES
        .iter()
        .map(|(code, _)| (*code, Some(*code)))
        .chain(unlisted.map(|code| (code, None)));
    for (code, listed) in codes {
        let class = expected_class(code);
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
            if class == Invalid {
                assert_eq!(
                    failure.problem(),
                    ProviderProblem::Misconfigured {
                        status: None,
                        code: listed,
                    },
                    "{step:?} {body}"
                );
            }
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
    let configuration = ProviderProblem::Misconfigured {
        status: None,
        code: None,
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
    // A non-zero code is an error even next to a token or an openid.
    for (step, body) in [
        (
            ProviderStep::TokenExchange,
            r#"{"access_token":"canary-token","error":100067}"#,
        ),
        (
            ProviderStep::OpenId,
            r#"{"client_id":"client-id","openid":"canary-openid","error":100014}"#,
        ),
    ] {
        let failure = failure(run(step, body).await);
        assert_eq!((failure.step(), failure.class()), (step, Refused), "{body}");
    }
    // An RFC 6749 code in text is read as one.
    let failure = failure(run(ProviderStep::TokenExchange, r#"{"error":"invalid_grant"}"#).await);
    assert_eq!(failure.class(), Refused);
}

/// Every text an error and its sources render.
fn chain_text(error: &(dyn std::error::Error + 'static)) -> String {
    std::iter::successors(Some(error), |error| error.source())
        .map(|error| format!("{error} {error:?}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// QQ sends the access token in the query of `/oauth2.0/me` and `get_user_info`. A request that
/// does not complete, at connect or in the body, keeps no trace of it in `raw()` or any source.
#[tokio::test]
async fn a_failed_request_keeps_the_access_token_out_of_raw() {
    const CUT_OFF: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{";
    const CUT_OFF_ERROR: &[u8] =
        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{";
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let client = http_builder().no_proxy().build().unwrap();
    for origin in [
        closed,
        serve_once(CUT_OFF).await,
        serve_once(CUT_OFF_ERROR).await,
    ] {
        let mut provider = crate::provider::test_support::tests_for_transport_config();
        provider.provider_kind = ExternalAuthProviderKind::Qq;
        provider.token_url = Some(format!("{origin}/oauth2.0/token"));
        let failure = failure(fetch_qq_openid(&client, &provider, "canary-access-token").await);
        assert_eq!(
            (failure.step(), failure.problem()),
            (ProviderStep::OpenId, ProviderProblem::Request),
            "{origin}"
        );
        let raw = failure.raw().expect("the transport error is kept");
        let text = chain_text(raw);
        assert!(!text.contains("canary-access-token"), "{text}");
        assert!(!text.contains("access_token="), "{text}");
    }
}
