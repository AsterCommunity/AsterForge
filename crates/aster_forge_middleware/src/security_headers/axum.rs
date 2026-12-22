//! Axum security-header adapter.
use crate::security_headers::{
    CONTENT_SECURITY_POLICY_DENY_VALUE, CONTENT_SECURITY_POLICY_VALUE, REFERRER_POLICY_VALUE,
    X_CONTENT_TYPE_OPTIONS_VALUE, X_FRAME_OPTIONS_VALUE,
};
use axum::{extract::Request, middleware::Next, response::Response};
use http::header::{HeaderName, HeaderValue};

/// Supplies missing defaults, preserving explicit product response policies. The default CSP
/// mirrors an existing `X-Frame-Options: DENY` with `frame-ancestors 'none'`; an existing CSP is
/// always preserved.
pub async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let frame_denied = response
        .headers()
        .get_all("x-frame-options")
        .iter()
        .any(|value| {
            value
                .to_str()
                .is_ok_and(|value| value.trim().eq_ignore_ascii_case("DENY"))
        });
    for (name, value) in [
        ("x-frame-options", X_FRAME_OPTIONS_VALUE),
        ("referrer-policy", REFERRER_POLICY_VALUE),
        ("x-content-type-options", X_CONTENT_TYPE_OPTIONS_VALUE),
    ] {
        response
            .headers_mut()
            .entry(HeaderName::from_static(name))
            .or_insert(HeaderValue::from_static(value));
    }
    response
        .headers_mut()
        .entry(HeaderName::from_static("content-security-policy"))
        .or_insert(HeaderValue::from_static(if frame_denied {
            CONTENT_SECURITY_POLICY_DENY_VALUE
        } else {
            CONTENT_SECURITY_POLICY_VALUE
        }));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, middleware, response::IntoResponse, routing::get};
    use http::{Request as HttpRequest, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn adds_defaults_and_preserves_explicit_product_headers_on_errors() {
        let router = Router::new()
            .route("/", get(|| async { "called" }))
            .route(
                "/strict",
                get(|| async {
                    let mut response = StatusCode::BAD_REQUEST.into_response();
                    response
                        .headers_mut()
                        .insert("referrer-policy", HeaderValue::from_static("no-referrer"));
                    response
                        .headers_mut()
                        .insert("x-frame-options", HeaderValue::from_static("DENY"));
                    response.headers_mut().insert(
                        "content-security-policy",
                        HeaderValue::from_static("default-src 'self'"),
                    );
                    response
                }),
            )
            .route(
                "/deny",
                get(|| async {
                    let mut response = StatusCode::OK.into_response();
                    response
                        .headers_mut()
                        .insert("x-frame-options", HeaderValue::from_static("DENY"));
                    response
                }),
            )
            .layer(middleware::from_fn(security_headers));
        for (path, referrer, frame, security_policy, status) in [
            (
                "/",
                REFERRER_POLICY_VALUE,
                X_FRAME_OPTIONS_VALUE,
                "frame-ancestors 'self'",
                StatusCode::OK,
            ),
            (
                "/strict",
                "no-referrer",
                "DENY",
                "default-src 'self'",
                StatusCode::BAD_REQUEST,
            ),
            (
                "/deny",
                REFERRER_POLICY_VALUE,
                "DENY",
                "frame-ancestors 'none'",
                StatusCode::OK,
            ),
            (
                "/missing",
                REFERRER_POLICY_VALUE,
                X_FRAME_OPTIONS_VALUE,
                "frame-ancestors 'self'",
                StatusCode::NOT_FOUND,
            ),
        ] {
            let response = router
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()["referrer-policy"], referrer);
            assert_eq!(response.headers()["x-frame-options"], frame);
            assert_eq!(
                response.headers()["content-security-policy"],
                security_policy
            );
            assert_eq!(
                response.headers()["x-content-type-options"],
                X_CONTENT_TYPE_OPTIONS_VALUE
            );
        }
    }
}
