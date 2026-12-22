//! Default security response headers for Actix Web services.
//!
//! These headers are intentionally limited to generic browser hardening. HSTS
//! is not set here because Aster services usually sit behind an HTTPS reverse
//! proxy, and that proxy should own HTTPS termination policy.

use std::fmt;

use actix_web::{
    Error,
    body::MessageBody,
    dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready},
    http::header::{HeaderName, HeaderValue},
};
use futures::future::{LocalBoxFuture, Ready, ready};

use crate::security_headers::{
    CONTENT_SECURITY_POLICY_DENY_VALUE, CONTENT_SECURITY_POLICY_VALUE, REFERRER_POLICY_VALUE,
    X_CONTENT_TYPE_OPTIONS_VALUE, X_FRAME_OPTIONS_VALUE,
};

/// The default security-headers middleware, returned by [`default_headers`].
///
/// Its `Transform` impl requires the wrapped service's future to be `'static`, matching the
/// middleware's `Service` impl.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultSecurityHeaders;

/// Builds the default security headers middleware.
#[must_use]
pub fn default_headers() -> DefaultSecurityHeaders {
    DefaultSecurityHeaders
}

impl<S, B> Transform<S, ServiceRequest> for DefaultSecurityHeaders
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    S::Future: 'static,
    B: MessageBody + 'static,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type Transform = DefaultSecurityHeadersMiddleware<S>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(DefaultSecurityHeadersMiddleware { service }))
    }
}

/// Service wrapper installed by [`DefaultSecurityHeaders`].
pub struct DefaultSecurityHeadersMiddleware<S> {
    service: S,
}

impl<S> fmt::Debug for DefaultSecurityHeadersMiddleware<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DefaultSecurityHeadersMiddleware")
            .finish_non_exhaustive()
    }
}

impl<S, B> Service<ServiceRequest> for DefaultSecurityHeadersMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    S::Future: 'static,
    B: MessageBody + 'static,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let future = self.service.call(req);
        Box::pin(async move {
            let mut response = future.await?;
            apply_default_headers(response.headers_mut());
            Ok(response)
        })
    }
}

/// Adds missing defaults; existing product headers win. An existing
/// `X-Frame-Options: DENY` selects `frame-ancestors 'none'` for the default CSP.
fn apply_default_headers(headers: &mut actix_web::http::header::HeaderMap) {
    let frame_denied = headers.get_all("x-frame-options").any(|value| {
        value
            .to_str()
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("DENY"))
    });
    for (name, value) in [
        ("x-frame-options", X_FRAME_OPTIONS_VALUE),
        ("referrer-policy", REFERRER_POLICY_VALUE),
        ("x-content-type-options", X_CONTENT_TYPE_OPTIONS_VALUE),
    ] {
        if !headers.contains_key(name) {
            headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
    }
    if !headers.contains_key("content-security-policy") {
        let value = if frame_denied {
            CONTENT_SECURITY_POLICY_DENY_VALUE
        } else {
            CONTENT_SECURITY_POLICY_VALUE
        };
        headers.insert(
            HeaderName::from_static("content-security-policy"),
            HeaderValue::from_static(value),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        REFERRER_POLICY_VALUE, X_CONTENT_TYPE_OPTIONS_VALUE, X_FRAME_OPTIONS_VALUE, default_headers,
    };
    use actix_web::{HttpResponse, http::header, test, web};

    #[actix_web::test]
    async fn default_headers_adds_security_headers() {
        let app = test::init_service(
            actix_web::App::new()
                .wrap(default_headers())
                .route("/", web::get().to(HttpResponse::Ok))
                .route(
                    "/deny",
                    web::get().to(|| async {
                        HttpResponse::Ok()
                            .insert_header(("x-frame-options", "DENY"))
                            .finish()
                    }),
                ),
        )
        .await;

        let request = test::TestRequest::get().uri("/").to_request();
        let response = test::call_service(&app, request).await;

        assert_eq!(
            response.headers().get("x-frame-options"),
            Some(&header::HeaderValue::from_static(X_FRAME_OPTIONS_VALUE))
        );
        assert_eq!(
            response.headers().get("content-security-policy"),
            Some(&header::HeaderValue::from_static("frame-ancestors 'self'"))
        );
        assert_eq!(
            response.headers().get("referrer-policy"),
            Some(&header::HeaderValue::from_static(REFERRER_POLICY_VALUE))
        );
        assert_eq!(
            response.headers().get("x-content-type-options"),
            Some(&header::HeaderValue::from_static(
                X_CONTENT_TYPE_OPTIONS_VALUE
            ))
        );

        let deny_request = test::TestRequest::get().uri("/deny").to_request();
        let deny_response = test::call_service(&app, deny_request).await;
        assert_eq!(
            deny_response.headers().get("x-frame-options"),
            Some(&header::HeaderValue::from_static("DENY"))
        );
        assert_eq!(
            deny_response.headers().get("content-security-policy"),
            Some(&header::HeaderValue::from_static("frame-ancestors 'none'"))
        );
    }
}
