//! GitHub's own replies, read by the GitHub driver at every step: its configuration codes and its
//! rate limits.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use actix_web::http::StatusCode;
use actix_web::{App, HttpResponse, HttpServer, web};
use aster_forge_logging::test_support::CapturedLogs;
use serde_json::json;

use super::*;
use crate::ProviderFailureClass::{self, Invalid, Refused, Unavailable};
use crate::provider::oauth2::fetch_userinfo;
use crate::provider::test_support::http_builder;
use crate::{OAuth2ErrorCode, ProviderFailure, ProviderReply};

/// How one endpoint answers: a status, its headers and a JSON body.
#[derive(Clone, Copy)]
enum Answer {
    Ok,
    /// 200 with GitHub's error document.
    Error(&'static str),
    /// 403 with these headers, as GitHub answers an exhausted rate limit or a forbidden call.
    Forbidden(&'static [(&'static str, &'static str)]),
}

const PRIMARY_LIMIT: &[(&str, &str)] = &[
    ("x-ratelimit-limit", "5000"),
    ("x-ratelimit-remaining", "0"),
    ("x-ratelimit-reset", "1700000000"),
];
const SECONDARY_LIMIT: &[(&str, &str)] = &[("retry-after", "60")];
const QUOTA_LEFT: &[(&str, &str)] = &[("x-ratelimit-remaining", "1")];

/// A scenario: how the token endpoint, `/user` and `/user/emails` answer.
type Scenario = [Answer; 3];

fn answer(answer: Answer, ok: serde_json::Value) -> HttpResponse {
    match answer {
        Answer::Ok => HttpResponse::Ok().json(ok),
        Answer::Error(code) => HttpResponse::Ok().json(json!({
            "error": code,
            "error_description": "canary-description",
        })),
        Answer::Forbidden(headers) => {
            let mut reply = HttpResponse::build(StatusCode::FORBIDDEN);
            for header in headers {
                reply.insert_header(*header);
            }
            reply.json(json!({ "message": "canary-message" }))
        }
    }
}

/// Starts a GitHub whose endpoints follow `scenario`, and returns a provider set to it.
fn start_github(scenario: Scenario) -> (ExternalAuthProviderConfig, actix_web::dev::ServerHandle) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = HttpServer::new(move || {
        let [token, user, emails] = scenario;
        App::new()
            .route(
                "/login/oauth/access_token",
                web::post().to(move || async move {
                    answer(
                        token,
                        json!({ "access_token": "canary-token", "token_type": "bearer" }),
                    )
                }),
            )
            .route(
                "/user",
                web::get().to(move || async move {
                    answer(user, json!({ "id": 42, "login": "octocat" }))
                }),
            )
            .route(
                "/user/emails",
                web::get().to(move || async move {
                    let email = json!({
                        "email": "octocat@example.com",
                        "primary": true,
                        "verified": true,
                    });
                    answer(emails, json!([email]))
                }),
            )
    })
    .workers(1)
    .listen(listener)
    .unwrap()
    .run();
    let handle = server.handle();
    tokio::spawn(server);

    let mut provider =
        github_oauth2_config(&crate::provider::test_support::tests_for_transport_config());
    provider.token_url = Some(format!("{origin}/login/oauth/access_token"));
    provider.userinfo_url = Some(format!("{origin}/user"));
    provider.outbound_http_client = Some(http_builder().no_proxy().build().unwrap());
    (provider, handle)
}

/// Signs in against `scenario`; no token, code or provider text reaches `Debug` or the logs.
async fn sign_in(scenario: Scenario) -> (Result<ExternalAuthProfile>, CapturedLogs) {
    let (provider, handle) = start_github(scenario);
    let logs = CapturedLogs::new();
    let result = logs
        .capture_future(exchange_github(
            &provider,
            ExternalAuthCallback {
                code: "canary-code".to_string(),
                nonce: None,
                pkce_verifier: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
                redirect_uri: "http://localhost/callback".to_string(),
            },
        ))
        .await;
    handle.stop(true).await;
    let rendered = format!("{result:?} {}", logs.text());
    assert!(!rendered.contains("canary"), "{rendered}");
    (result, logs)
}

fn failure<T: std::fmt::Debug>(result: Result<T>) -> ProviderFailure {
    match result {
        Err(ExternalAuthError::Provider(failure)) => failure,
        other => panic!("expected a provider failure: {other:?}"),
    }
}

#[actix_web::test]
async fn a_github_sign_in_reads_the_verified_primary_email() {
    let (profile, _) = sign_in([Answer::Ok; 3]).await;
    let profile = profile.unwrap();
    assert_eq!(profile.subject, "42");
    assert_eq!(profile.email.as_deref(), Some("octocat@example.com"));
    assert_eq!(
        profile.email_verification,
        crate::flow::EmailVerification::Verified
    );
}

/// GitHub's 403 with `x-ratelimit-remaining: 0` or `retry-after` is a rate limit at every step;
/// a 403 without them, or with quota left, is not.
#[actix_web::test]
async fn github_rate_limits_are_unavailable_at_every_step() {
    use Answer::{Forbidden, Ok};
    for (step, at) in [
        (ProviderStep::TokenExchange, 0),
        (ProviderStep::Userinfo, 1),
        (ProviderStep::Emails, 2),
    ] {
        for (headers, problem, class) in [
            (
                PRIMARY_LIMIT,
                ProviderProblem::RateLimited { status: 403 },
                Unavailable,
            ),
            (
                SECONDARY_LIMIT,
                ProviderProblem::RateLimited { status: 403 },
                Unavailable,
            ),
            (
                QUOTA_LEFT,
                ProviderProblem::Status {
                    status: 403,
                    error_code: None,
                },
                Invalid,
            ),
            (
                &[],
                ProviderProblem::Status {
                    status: 403,
                    error_code: None,
                },
                Invalid,
            ),
        ] {
            let mut scenario = [Ok; 3];
            scenario[at] = Forbidden(headers);
            let (result, _) = sign_in(scenario).await;
            let failure = failure(result);
            assert_eq!(
                (failure.step(), failure.problem(), failure.class()),
                (step, problem, class),
                "{step:?} {headers:?}"
            );
        }
    }
}

/// GitHub's two configuration codes are `Misconfigured` with the code, logged as
/// `provider_code`; its other two codes are refusals of this sign-in.
#[actix_web::test]
async fn github_token_codes_are_read_by_the_github_driver() {
    let cases: [(&str, ProviderProblem, ProviderFailureClass); 4] = [
        (
            "incorrect_client_credentials",
            ProviderProblem::Misconfigured {
                status: None,
                code: Some("incorrect_client_credentials"),
            },
            Invalid,
        ),
        (
            "redirect_uri_mismatch",
            ProviderProblem::Misconfigured {
                status: None,
                code: Some("redirect_uri_mismatch"),
            },
            Invalid,
        ),
        (
            "bad_verification_code",
            ProviderProblem::Refused {
                error_code: Some(OAuth2ErrorCode::Other),
            },
            Refused,
        ),
        (
            "unverified_user_email",
            ProviderProblem::Refused {
                error_code: Some(OAuth2ErrorCode::Other),
            },
            Refused,
        ),
    ];
    for (code, problem, class) in cases {
        let (result, logs) = sign_in([Answer::Error(code), Answer::Ok, Answer::Ok]).await;
        let failure = failure(result);
        assert_eq!(
            (failure.step(), failure.problem(), failure.class()),
            (ProviderStep::TokenExchange, problem, class),
            "{code}"
        );
        assert_eq!(
            failure.reply().and_then(ProviderReply::error),
            Some(code),
            "{code}"
        );
        let logged: Vec<_> = logs
            .events()
            .into_iter()
            .filter(|event| event.field("step") == Some("token_exchange"))
            .map(|event| event.field("provider_code").map(str::to_owned))
            .collect();
        let expected = (class == Invalid).then(|| code.to_owned());
        assert_eq!(logged, [expected], "{code}");
    }
}

/// The rate-limit rule is GitHub's: the generic `OAuth2` rules read the same 403 by its status.
#[actix_web::test]
async fn the_generic_rules_do_not_read_github_rate_limits() {
    let (provider, handle) =
        start_github([Answer::Ok, Answer::Forbidden(PRIMARY_LIMIT), Answer::Ok]);
    let client = oauth2_http_client(&provider).unwrap();
    let generic = failure(fetch_userinfo(&client, &provider, "token", rfc_problem).await);
    let github = failure(fetch_userinfo(&client, &provider, "token", github_problem).await);
    handle.stop(true).await;
    assert_eq!(generic.class(), Invalid);
    assert_eq!(github.class(), Unavailable);
}
