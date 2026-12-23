//! HTTP version, authority selection and refusal contracts for both transports.

use std::net::SocketAddr;

use actix_web::{App, HttpResponse, http::Version as ActixVersion, test as actix_test, web};
use aster_forge_utils::net::Scheme;
use aster_forge_utils::url::{PublicSiteOrigins, RequestOrigin};
use axum::{Extension, Router, body::Body, extract::ConnectInfo, middleware};
use http::{Request, StatusCode, Version};
use tower::ServiceExt;

use super::{client_address_config, trusted};

// Transport versions, target, literal Host field lines, and the configured origin picked
// without forwarding. None means the request must not reach the handler.
type Case = (
    (ActixVersion, Version),
    &'static str,
    &'static [&'static str],
    Option<&'static str>,
);

fn cases() -> Vec<Case> {
    let legacy = (ActixVersion::HTTP_10, Version::HTTP_10);
    let h1 = (ActixVersion::HTTP_11, Version::HTTP_11);
    let h2 = (ActixVersion::HTTP_2, Version::HTTP_2);
    let h3 = (ActixVersion::HTTP_3, Version::HTTP_3);
    let absolute = "http://target.example/";
    let target = Some("http://target.example");
    let fallback = Some("http://lan.example.com");
    let field = Some("http://other.example");
    vec![
        (legacy, "/", &[], fallback),
        (legacy, absolute, &[], target),
        (legacy, "/", &["other.example"], field),
        (legacy, "/", &["bad host"], None),
        (legacy, "/", &["other.example", "other.example"], None),
        (h1, "/", &["OTHER.example:80"], field),
        (h1, "/", &["other.example:"], field),
        (
            h1,
            "/",
            &["[2001:db8::1]:8080"],
            Some("http://[2001:db8::1]:8080"),
        ),
        (h1, "/", &["192.0.2.1:80"], Some("http://192.0.2.1")),
        (h1, absolute, &["other.example"], target),
        (h1, "/", &[], None),
        (h1, absolute, &[], None),
        (h1, "/", &[""], None),
        (h1, "/", &["bad host"], None),
        (h1, "/", &["é.example"], None),
        (h1, "/", &["user@other.example"], None),
        (h1, "/", &["other.example:abc"], None),
        (h1, "/", &["other.example", "other.example"], None),
        (h1, absolute, &["other.example", "target.example"], None),
        (h1, absolute, &["bad host"], None),
        (h1, absolute, &[""], None),
        (h1, absolute, &["é.example"], None),
        (h1, "http://user@target.example/", &["other.example"], None),
        (h1, "http://target.example:abc/", &["other.example"], None),
        (h2, absolute, &[], target),
        (
            h2,
            "https://target.example/",
            &["target.example:443"],
            target,
        ),
        (h2, "/", &["other.example"], field),
        (h2, "/", &[], None),
        (h2, absolute, &["TARGET.example:80"], target),
        (h2, absolute, &[""], None),
        (h2, absolute, &["é.example"], None),
        (h2, absolute, &["other.example"], None),
        (h2, absolute, &["target.example:443"], None),
        (h2, absolute, &["target.example", "target.example"], None),
        (h3, absolute, &[], target),
        (h3, "/", &["other.example"], field),
        (h3, "/", &[], None),
        (h3, absolute, &["target.example"], target),
        (h3, absolute, &["other.example"], None),
        (h3, absolute, &["target.example:80"], None),
    ]
}

// Do not use the ordinary HTTP/1.1 fixtures: they would supply a missing Host.
fn requests(
    case: &Case,
    peer: SocketAddr,
    forwarded: Option<&'static str>,
) -> (actix_test::TestRequest, Request<Body>) {
    let ((actix_version, version), uri, hosts, _) = *case;
    let mut left = actix_test::TestRequest::get()
        .uri(uri)
        .version(actix_version)
        .peer_addr(peer);
    let mut right = Request::builder()
        .uri(uri)
        .version(version)
        .extension(ConnectInfo(peer));
    for &value in hosts {
        left = left.append_header((
            "Host",
            actix_web::http::header::HeaderValue::from_bytes(value.as_bytes()).unwrap(),
        ));
        right = right.header(
            "host",
            http::HeaderValue::from_bytes(value.as_bytes()).unwrap(),
        );
    }
    if let Some(host) = forwarded {
        left = left.insert_header(("x-forwarded-host", host));
        right = right.header("x-forwarded-host", host);
    }
    (left, right.body(Body::empty()).unwrap())
}

/// A trusted proxy can override the resolved origin but cannot repair a malformed request.
/// Compare the rendered response, not just the status on the Actix error.
#[actix_web::test]
async fn request_authority_and_host_refusals_agree_across_http_versions() {
    let origins: PublicSiteOrigins = r#"[
        "http://lan.example.com", "http://target.example", "http://other.example",
        "http://proxy.example", "http://[2001:db8::1]:8080", "http://192.0.2.1"
    ]"#
    .parse()
    .unwrap();
    let pick = move |origin: &RequestOrigin| {
        origins
            .for_request(origin)
            .map(|origin| origin.as_str().to_owned())
            .unwrap_or_default()
    };
    let (actix_pick, axum_pick) = (pick.clone(), pick);
    let actix = actix_test::init_service(
        App::new()
            .wrap(crate::client_ip::actix::ClientAddressMiddleware::new(
                trusted(),
            ))
            .default_service(web::to(move |origin: web::ReqData<RequestOrigin>| {
                let picked = actix_pick(&origin);
                async move { HttpResponse::Ok().body(picked) }
            })),
    )
    .await;
    let axum = Router::new()
        .fallback(
            move |Extension(origin): Extension<RequestOrigin>| async move { axum_pick(&origin) },
        )
        .layer(middleware::from_fn_with_state(
            client_address_config(Scheme::Http),
            crate::client_ip::axum::client_address,
        ));
    let cases = cases();
    for (peer, forwarded) in [
        ("203.0.113.9:4000", None),
        ("10.0.0.2:4000", Some("proxy.example")),
    ] {
        let peer: SocketAddr = peer.parse().unwrap();
        for case in &cases {
            let (_, _, _, expected) = *case;
            let (left, right) = requests(case, peer, forwarded);
            let left = match actix_test::try_call_service(&actix, left.to_request()).await {
                Ok(response) => response.into_parts().1,
                Err(error) => error.error_response(),
            };
            let right = axum.clone().oneshot(right).await.unwrap();
            let status = if expected.is_some() {
                StatusCode::OK
            } else {
                StatusCode::BAD_REQUEST
            };
            assert_eq!(
                left.status().as_u16(),
                status.as_u16(),
                "actix {case:?} via {peer}"
            );
            assert_eq!(right.status(), status, "axum {case:?} via {peer}");
            if expected.is_none() {
                assert!(
                    !left.headers().contains_key("content-type"),
                    "actix {case:?} via {peer}"
                );
                assert!(
                    !right.headers().contains_key("content-type"),
                    "axum {case:?} via {peer}"
                );
            }
            let body = match (expected, forwarded) {
                (None, _) => "",
                (Some(_), Some(_)) => "http://proxy.example",
                (Some(origin), None) => origin,
            }
            .as_bytes();
            assert_eq!(
                actix_web::body::to_bytes(left.into_body()).await.unwrap(),
                body,
                "actix {case:?} via {peer}"
            );
            assert_eq!(
                axum::body::to_bytes(right.into_body(), 1024).await.unwrap(),
                body,
                "axum {case:?} via {peer}"
            );
        }
    }
}
