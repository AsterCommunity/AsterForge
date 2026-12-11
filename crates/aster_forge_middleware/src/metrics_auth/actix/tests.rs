#![expect(
    clippy::arithmetic_side_effects,
    clippy::future_not_send,
    reason = "test code: a panic fails the test"
)]
use std::cell::Cell;
use std::rc::Rc;

use actix_web::http::StatusCode;
use actix_web::{App, HttpResponse, test as actix_test, web};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor, hash_password,
};
use futures::FutureExt;

use super::*;

const USER: &str = "prometheus";
const PASSWORD: &str = "pass:with:colons";
const REALM: MetricsRealm = MetricsRealm::new("Forge test metrics");

fn hash(password: &str) -> String {
    let policy = PasswordHashPolicy::new(
        PasswordHashWorkFactor::new(8, 1, 1, 32).unwrap(),
        PasswordHashVerificationLimits::default(),
    )
    .unwrap();
    hash_password(password, &policy).unwrap()
}

fn config_for(username: &str, password: &str) -> MetricsBasicAuthConfig {
    MetricsBasicAuthConfig {
        enabled: true,
        username: username.to_owned(),
        password_hash: hash(password),
    }
}

fn auth() -> MetricsBasicAuth {
    MetricsBasicAuth::new(config_for(USER, PASSWORD), REALM)
}

fn basic(user: &str, password: &str) -> String {
    format!(
        "Basic {}",
        BASE64_STANDARD.encode(format!("{user}:{password}"))
    )
}

fn basic_raw(payload: &[u8]) -> String {
    format!("Basic {}", BASE64_STANDARD.encode(payload))
}

fn request_with(value: Option<&str>) -> HttpRequest {
    let mut builder = actix_test::TestRequest::get();
    if let Some(value) = value {
        builder = builder.insert_header((header::AUTHORIZATION, value));
    }
    builder.to_http_request()
}

fn parse(value: &str) -> Option<(String, String)> {
    BasicCredentials::parse(request_with(Some(value)).headers())
        .map(|credentials| (credentials.username, credentials.password))
}

/// Scrape-shaped app: the downstream handler counts calls and sets its own cache policy and
/// content type, so tests can prove that rejected requests never reach it and that accepted
/// responses keep the downstream body and content type while gaining `no-store`.
macro_rules! scrape_app {
    ($auth:expr, $calls:expr) => {{
        let calls = Rc::clone(&$calls);
        actix_test::init_service(
            App::new().app_data($auth).service(
                web::resource("/metrics")
                    .route(web::get().to(move || {
                        let calls = Rc::clone(&calls);
                        async move {
                            calls.set(calls.get() + 1);
                            HttpResponse::Ok()
                                .insert_header((header::CACHE_CONTROL, "public, max-age=60"))
                                .content_type("text/plain; version=0.0.4; charset=utf-8")
                                .body("forge_metric 1\n")
                        }
                    }))
                    .wrap(MetricsBasicAuthMiddleware),
            ),
        )
        .await
    }};
}

async fn assert_challenge(response: ServiceResponse<impl MessageBody>) {
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
        "Basic realm=\"Forge test metrics\""
    );
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    assert!(response.headers().get(header::CONTENT_TYPE).is_none());
    assert!(actix_test::read_body(response).await.is_empty());
}

#[actix_web::test]
async fn every_invalid_credential_gets_the_same_empty_challenge_without_reaching_the_route() {
    let calls = Rc::new(Cell::new(0));
    let app = scrape_app!(web::Data::new(auth()), calls);
    let cases = [
        None,
        Some("Bearer jwt".to_owned()),
        Some("Basic".to_owned()),
        Some("Basic ".to_owned()),
        Some("Basic !!".to_owned()),
        Some(format!(
            "Basic\t{}",
            BASE64_STANDARD.encode(format!("{USER}:{PASSWORD}"))
        )),
        Some(format!(
            "Basic{}",
            BASE64_STANDARD.encode(format!("{USER}:{PASSWORD}"))
        )),
        Some(format!(
            "Digest {}",
            BASE64_STANDARD.encode(format!("{USER}:{PASSWORD}"))
        )),
        Some("Basic Og==".to_owned()),
        Some(basic_raw(b"no-colon")),
        Some(basic("wrong", PASSWORD)),
        Some(basic(USER, "wrong")),
        Some(basic(&USER.to_uppercase(), PASSWORD)),
        Some(basic(USER, &PASSWORD.to_uppercase())),
        Some(basic(&format!("{USER} "), PASSWORD)),
        Some(basic_raw(&[0xff, b':', b'x'])),
        Some(basic_raw(b"prometheus:\xffpass")),
        Some(basic(USER, &format!("{PASSWORD}\n"))),
        Some(basic(&format!("{USER}\0"), PASSWORD)),
    ];
    for header_value in cases {
        let mut request = actix_test::TestRequest::get().uri("/metrics");
        if let Some(value) = &header_value {
            request = request.insert_header((header::AUTHORIZATION, value.as_str()));
        }
        let response = actix_test::call_service(&app, request.to_request()).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{header_value:?} must be rejected"
        );
        assert_challenge(response).await;
    }
    assert_eq!(calls.get(), 0);
}

#[actix_web::test]
async fn duplicate_authorization_headers_are_rejected_even_when_both_are_valid() {
    let calls = Rc::new(Cell::new(0));
    let app = scrape_app!(web::Data::new(auth()), calls);
    let valid = basic(USER, PASSWORD);
    for second in [valid.clone(), basic(USER, "wrong"), "Bearer jwt".to_owned()] {
        let response = actix_test::call_service(
            &app,
            actix_test::TestRequest::get()
                .uri("/metrics")
                .append_header((header::AUTHORIZATION, valid.as_str()))
                .append_header((header::AUTHORIZATION, second))
                .to_request(),
        )
        .await;
        assert_challenge(response).await;
    }
    assert_eq!(calls.get(), 0);
}

#[actix_web::test]
async fn non_visible_ascii_header_bytes_are_rejected() {
    let calls = Rc::new(Cell::new(0));
    let app = scrape_app!(web::Data::new(auth()), calls);
    let mut value = basic(USER, PASSWORD).into_bytes();
    value.push(0xe9);
    let response = actix_test::call_service(
        &app,
        actix_test::TestRequest::get()
            .uri("/metrics")
            .insert_header((
                header::AUTHORIZATION,
                HeaderValue::from_bytes(&value).unwrap(),
            ))
            .to_request(),
    )
    .await;
    assert_challenge(response).await;
    assert_eq!(calls.get(), 0);
}

#[actix_web::test]
async fn valid_credentials_with_any_scheme_case_reach_the_route_and_force_no_store() {
    let calls = Rc::new(Cell::new(0));
    let app = scrape_app!(web::Data::new(auth()), calls);
    let encoded = BASE64_STANDARD.encode(format!("{USER}:{PASSWORD}"));
    for scheme in ["Basic", "basic", "BASIC", "bAsIc"] {
        let response = actix_test::call_service(
            &app,
            actix_test::TestRequest::get()
                .uri("/metrics")
                .insert_header((header::AUTHORIZATION, format!("{scheme} {encoded}")))
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{scheme}");
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert!(response.headers().get(header::WWW_AUTHENTICATE).is_none());
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain; version=0.0.4; charset=utf-8"
        );
        assert_eq!(actix_test::read_body(response).await, "forge_metric 1\n");
    }
    assert_eq!(calls.get(), 4);
}

#[actix_web::test]
async fn disabled_auth_is_a_passthrough_that_still_forces_no_store() {
    let mut config = config_for(USER, PASSWORD);
    config.enabled = false;
    let auth = web::Data::new(MetricsBasicAuth::new(config, REALM));
    assert!(!auth.enabled());
    let calls = Rc::new(Cell::new(0));
    let app = scrape_app!(auth.clone(), calls);
    for header_value in [
        None,
        Some("Bearer jwt"),
        Some("Basic !!"),
        Some("Basic Og=="),
    ] {
        assert_eq!(
            auth.authorize(&request_with(header_value)).await,
            ScrapeAccess::Allowed
        );
        let mut request = actix_test::TestRequest::get().uri("/metrics");
        if let Some(value) = header_value {
            request = request.insert_header((header::AUTHORIZATION, value));
        }
        let response = actix_test::call_service(&app, request.to_request()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
    }
    // Duplicate headers are not inspected either when authentication is off.
    let response = actix_test::call_service(
        &app,
        actix_test::TestRequest::get()
            .uri("/metrics")
            .append_header((header::AUTHORIZATION, "Basic a"))
            .append_header((header::AUTHORIZATION, "Basic b"))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(calls.get(), 5);
    // The default configuration is disabled, which is how products mount the checker
    // unconditionally when no basic-auth section is configured.
    assert!(!MetricsBasicAuth::new(MetricsBasicAuthConfig::default(), REALM).enabled());
}

#[test]
fn parser_keeps_password_colons_and_accepts_an_empty_pair() {
    assert_eq!(
        parse(&basic(USER, PASSWORD)),
        Some((USER.to_owned(), PASSWORD.to_owned()))
    );
    // Config validation rejects a colon in the username, so every later colon is password.
    assert_eq!(
        parse(&basic("us:er", "pass")),
        Some(("us".to_owned(), "er:pass".to_owned()))
    );
    assert_eq!(parse("Basic Og=="), Some((String::new(), String::new())));
    // Only canonical padded Base64 decodes.
    assert_eq!(
        parse("Basic YTpiYw=="),
        Some(("a".to_owned(), "bc".to_owned()))
    );
    assert!(parse("Basic YTpiYw").is_none());
    // One or more spaces may separate the scheme from the token; other whitespace may not.
    assert_eq!(
        parse("Basic    YTpiYw=="),
        Some(("a".to_owned(), "bc".to_owned()))
    );
    assert!(parse("Basic \tYTpiYw==").is_none());
    assert!(parse("Basic YTpi Yw==").is_none());
    assert!(parse("Basic    ").is_none());
}

#[test]
fn authorization_header_cap_is_inclusive_at_the_limit() {
    let at_limit = format!("Basic {}", "A".repeat(MAX_AUTHORIZATION_HEADER_LEN - 6));
    let over_limit = format!("{at_limit}A");
    assert_eq!(at_limit.len(), MAX_AUTHORIZATION_HEADER_LEN);
    assert!(single_bounded_authorization(request_with(Some(&at_limit)).headers()).is_some());
    assert!(single_bounded_authorization(request_with(Some(&over_limit)).headers()).is_none());
    // The largest credential the field caps allow still fits well inside the header cap.
    let largest = basic(&"u".repeat(MAX_USERNAME_LEN), &"p".repeat(MAX_PASSWORD_LEN));
    assert!(largest.len() < MAX_AUTHORIZATION_HEADER_LEN);
    assert!(parse(&largest).is_some());
}

#[test]
fn field_caps_are_inclusive_and_count_bytes() {
    let user_at = "u".repeat(MAX_USERNAME_LEN);
    let password_at = "p".repeat(MAX_PASSWORD_LEN);
    assert!(parse(&basic(&user_at, "x")).is_some());
    assert!(parse(&basic(&format!("{user_at}u"), "x")).is_none());
    assert!(parse(&basic("u", &password_at)).is_some());
    assert!(parse(&basic("u", &format!("{password_at}p"))).is_none());
    // 86 three-byte characters are 258 bytes: over the cap although only 86 characters.
    assert!(parse(&basic(&"猫".repeat(86), "x")).is_none());
    assert!(parse(&basic(&"猫".repeat(85), "x")).is_some());
    assert!(parse(&basic("u", &"猫".repeat(MAX_PASSWORD_LEN / 3 + 1))).is_none());
}

#[test]
fn control_characters_in_either_field_are_rejected() {
    for control in [
        '\0', '\t', '\n', '\r', '\u{1b}', '\u{7f}', '\u{85}', '\u{9f}',
    ] {
        assert!(
            parse(&basic(&format!("pro{control}metheus"), PASSWORD)).is_none(),
            "username with {control:?}"
        );
        assert!(
            parse(&basic(USER, &format!("pass{control}word"))).is_none(),
            "password with {control:?}"
        );
    }
    // Non-control Unicode is ordinary credential text.
    assert!(parse(&basic("普罗米修斯", "密码 with spaces")).is_some());
}

#[actix_web::test]
async fn caps_hold_end_to_end_for_a_credential_at_the_limits() {
    let user = "u".repeat(MAX_USERNAME_LEN);
    let password = "p".repeat(MAX_PASSWORD_LEN);
    let auth = MetricsBasicAuth::new(config_for(&user, &password), REALM);
    assert_eq!(
        auth.authorize(&request_with(Some(&basic(&user, &password))))
            .await,
        ScrapeAccess::Allowed
    );
    assert_eq!(
        auth.authorize(&request_with(Some(&basic(&user, &format!("{password}p")))))
            .await,
        ScrapeAccess::Refused
    );
    assert_eq!(
        auth.authorize(&request_with(Some(&basic(&format!("{user}u"), &password))))
            .await,
        ScrapeAccess::Refused
    );
}

#[actix_web::test]
async fn rotation_requires_a_new_snapshot() {
    let first = auth();
    let old = request_with(Some(&basic(USER, PASSWORD)));
    let new = request_with(Some(&basic(USER, "rotated-password")));
    assert_eq!(first.authorize(&old).await, ScrapeAccess::Allowed);
    assert_eq!(first.authorize(&new).await, ScrapeAccess::Refused);

    let rotated = MetricsBasicAuth::new(config_for(USER, "rotated-password"), REALM);
    assert_eq!(rotated.authorize(&old).await, ScrapeAccess::Refused);
    assert_eq!(rotated.authorize(&new).await, ScrapeAccess::Allowed);
    // The earlier instance keeps its own snapshot.
    assert_eq!(first.authorize(&old).await, ScrapeAccess::Allowed);
}

#[actix_web::test]
async fn malformed_stored_hash_fails_closed() {
    let auth = MetricsBasicAuth::new(
        MetricsBasicAuthConfig {
            enabled: true,
            username: USER.to_owned(),
            password_hash: "not-a-phc-string".to_owned(),
        },
        REALM,
    );
    assert_eq!(
        auth.authorize(&request_with(Some(&basic(USER, PASSWORD))))
            .await,
        ScrapeAccess::Refused
    );
}

#[test]
fn realm_must_fit_an_unescaped_quoted_string() {
    const DRIVE: MetricsRealm = MetricsRealm::new("AsterDrive metrics");
    // A `const` refuses these at compile time (the `compile_fail` doctest on `MetricsRealm`);
    // evaluated at run time, the same check panics.
    for realm in [
        "",
        "quote\"realm",
        "back\\slash",
        "line\nbreak",
        "tab\there",
        "nul\0byte",
        "unit\u{1f}separator",
        "del\u{7f}",
        "猫 metrics",
        "caf\u{e9}",
    ] {
        assert!(
            std::panic::catch_unwind(|| MetricsRealm::new(realm)).is_err(),
            "{realm:?}"
        );
    }
    // The printable ASCII bounds and every punctuation mark but `"` and `\` are accepted.
    for realm in [
        " ",
        "~",
        " ~!#$%&'()*+,-./:;<=>?@[]^_`{|}",
        "AsterDrive metrics",
    ] {
        assert_eq!(MetricsRealm::new(realm).as_str(), realm);
    }
    let auth = MetricsBasicAuth::new(MetricsBasicAuthConfig::default(), DRIVE);
    assert_eq!(
        auth.unauthorized()
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .unwrap(),
        "Basic realm=\"AsterDrive metrics\""
    );
    let edge = MetricsBasicAuth::new(
        MetricsBasicAuthConfig::default(),
        MetricsRealm::new(" ~!#$%&'()*+,-./:;<=>?@[]^_`{|}"),
    );
    assert_eq!(
        edge.unauthorized()
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .unwrap(),
        "Basic realm=\" ~!#$%&'()*+,-./:;<=>?@[]^_`{|}\""
    );
}

#[test]
fn debug_output_redacts_the_credential() {
    let config = config_for(USER, PASSWORD);
    let password_hash = config.password_hash.clone();
    let debug = format!("{:?}", MetricsBasicAuth::new(config, REALM));
    assert!(!debug.contains(&password_hash));
    assert!(!debug.contains(USER));
    assert!(!debug.contains(PASSWORD));
}

/// Saturates the checker's default two-permit budget deterministically: the only blocking
/// thread is parked, so each started verification holds its permit while its Argon2 job waits
/// in the blocking queue. Dropping the HTTP future does not release the permit.
#[test]
fn saturated_budget_fails_closed_with_a_warning_and_checks_the_password_before_the_username() {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    logs.capture(|| {
        executor.block_on(async {
            let (entered, wait_entered) = tokio::sync::oneshot::channel();
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                entered.send(()).unwrap();
                gate.recv().unwrap();
            });
            wait_entered.await.unwrap();

            let auth = web::Data::new(auth());
            // Wrong usernames still start password work and take both permits: the username is
            // compared only after verification, so it cannot short-circuit the Argon2 cost.
            for _ in 0..2 {
                assert!(
                    auth.authorize(&request_with(Some(&basic("intruder", PASSWORD))))
                        .now_or_never()
                        .is_none()
                );
            }
            assert_eq!(logs.text(), "");

            let valid = request_with(Some(&basic(USER, PASSWORD)));
            // A queued verification would hang here; the timeout turns that into a failure.
            let saturated =
                tokio::time::timeout(std::time::Duration::from_secs(5), auth.authorize(&valid))
                    .await;
            assert_eq!(saturated, Ok(ScrapeAccess::Refused));
            assert!(logs.text().contains("password budget is saturated"));
            // Capacity, not a fault: DEBUG, never WARN.
            let events = logs.events();
            assert!(
                events
                    .iter()
                    .all(|event| event.level == aster_forge_logging::Level::Debug
                        && event.field("reason") == Some("password_budget_saturated"))
            );
            // Every worker's clone of the registered `Data` shares the saturated budget.
            assert_eq!(auth.clone().authorize(&valid).await, ScrapeAccess::Refused);

            // The middleware answers the same empty challenge while saturated.
            let calls = Rc::new(Cell::new(0));
            let app = scrape_app!(auth.clone(), calls);
            let response = actix_test::call_service(
                &app,
                actix_test::TestRequest::get()
                    .uri("/metrics")
                    .insert_header((header::AUTHORIZATION, basic(USER, PASSWORD)))
                    .to_request(),
            )
            .await;
            assert_challenge(response).await;
            assert_eq!(calls.get(), 0);

            // Releasing the blocking pool lets the queued jobs finish and return their permits.
            release.send(()).unwrap();
            blocker.await.unwrap();
            let recovered = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if auth.authorize(&valid).await == ScrapeAccess::Allowed {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert!(
                recovered.is_ok(),
                "budget should recover after the queued jobs finish"
            );
        });
    });
    // Credentials never reach the log stream.
    let text = logs.text();
    assert!(!text.contains(PASSWORD));
    assert!(!text.contains("intruder"));
}

#[actix_web::test]
async fn missing_registration_fails_closed_with_a_generic_challenge() {
    let calls = Rc::new(Cell::new(0));
    let handler_calls = Rc::clone(&calls);
    let app = actix_test::init_service(
        App::new().service(
            web::resource("/metrics")
                .route(web::get().to(move || {
                    let calls = Rc::clone(&handler_calls);
                    async move {
                        calls.set(calls.get() + 1);
                        HttpResponse::Ok().finish()
                    }
                }))
                .wrap(MetricsBasicAuthMiddleware),
        ),
    )
    .await;
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    for header_value in [None, Some(basic(USER, PASSWORD)), None] {
        let mut request = actix_test::TestRequest::get().uri("/metrics");
        if let Some(value) = header_value {
            request = request.insert_header((header::AUTHORIZATION, value));
        }
        let response = logs
            .capture_future(actix_test::call_service(&app, request.to_request()))
            .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Basic realm=\"metrics\""
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert!(actix_test::read_body(response).await.is_empty());
    }
    assert_eq!(calls.get(), 0);
    // A fixed misconfiguration: one WARN, then DEBUG for every later scrape.
    let levels: Vec<_> = logs.events().iter().map(|event| event.level).collect();
    assert_eq!(
        levels,
        [
            aster_forge_logging::Level::Warn,
            aster_forge_logging::Level::Debug,
            aster_forge_logging::Level::Debug
        ]
    );
    assert!(!logs.text().contains(PASSWORD));
}
