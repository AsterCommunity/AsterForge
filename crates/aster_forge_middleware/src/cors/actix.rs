//! Runtime CORS middleware for Actix Web services.
//!
//! Aster products often store CORS settings in runtime configuration rather than in a static Actix
//! builder. This module owns the reusable middleware mechanics: reading `Origin`, rejecting
//! disallowed cross-origin requests, handling preflight requests, applying CORS response headers,
//! and maintaining `Vary`. Product crates provide a policy resolver, exempt-path predicate,
//! allowed/exposed header lists, and error mapping.

use std::rc::Rc;
use std::sync::Arc;

use actix_web::{
    Error, HttpResponse,
    body::{EitherBody, MessageBody},
    dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready},
    http::{
        header,
        header::{HeaderMap, HeaderValue},
    },
};
use futures::future::{LocalBoxFuture, Ready, ok};

use crate::cors::{CorsDecision, CorsSettings};
use crate::cors::{CorsMiddlewareError, CorsMiddlewareErrorKind, CorsRejection, RuntimeCorsPolicy};

type PolicyResolver = dyn Fn(&ServiceRequest) -> Result<Arc<RuntimeCorsPolicy>, Error>;
type ExemptPathPredicate = dyn Fn(&str) -> bool;
type ErrorMapper = dyn Fn(CorsMiddlewareError) -> Error;
type RejectionResponse = dyn Fn(CorsRejection) -> HttpResponse;
type OriginResolver = dyn Fn(&ServiceRequest) -> Result<Option<String>, Error>;

/// Runtime CORS middleware configuration.
pub struct RuntimeCorsConfig {
    settings: CorsSettings,
    policy: Rc<PolicyResolver>,
    exempt_path: Rc<ExemptPathPredicate>,
    map_error: Rc<ErrorMapper>,
    request_origin: Rc<OriginResolver>,
    rejection_response: Rc<RejectionResponse>,
}

impl RuntimeCorsConfig {
    /// Builds a configuration from product-provided callbacks.
    ///
    /// `policy` runs for every request that carries an `Origin` header outside `exempt_path`,
    /// never for the others. It hands out the current policy, already parsed: keep it in an
    /// `aster_forge_config::system::DerivedConfig`, so a setting is parsed, and an invalid one logged,
    /// once per change.
    pub fn new<P, X, M>(policy: P, exempt_path: X, map_error: M) -> Self
    where
        P: Fn(&ServiceRequest) -> Result<Arc<RuntimeCorsPolicy>, Error> + 'static,
        X: Fn(&str) -> bool + 'static,
        M: Fn(CorsMiddlewareError) -> Error + 'static,
    {
        Self {
            settings: CorsSettings::default(),
            policy: Rc::new(policy),
            exempt_path: Rc::new(exempt_path),
            map_error: Rc::new(map_error),
            request_origin: Rc::new(|_| Ok(None)),
            rejection_response: Rc::new(|_| HttpResponse::Forbidden().finish()),
        }
    }

    /// Provides the product-trusted origin of the request (its configured public origin, as
    /// `scheme://host`), which lets a same-origin request through without a policy match, like
    /// the Axum adapter. The default `None` disables that bypass: the connection's `Host` and
    /// forwarded headers are never trusted (#615).
    #[must_use]
    pub fn request_origin<R>(mut self, resolver: R) -> Self
    where
        R: Fn(&ServiceRequest) -> Result<Option<String>, Error> + 'static,
    {
        self.request_origin = Rc::new(resolver);
        self
    }

    /// Overrides the default empty 403 for policy denials, without invoking the handler.
    ///
    /// Products own the status, body and non-CORS headers. Forge removes CORS grant headers and
    /// merges the required `Vary` fields. Invalid response headers go to the error mapper.
    /// Request parsing and preflight/actual response errors use the error mapper instead.
    #[must_use]
    pub fn rejection_response<F>(mut self, factory: F) -> Self
    where
        F: Fn(CorsRejection) -> HttpResponse + 'static,
    {
        self.rejection_response = Rc::new(factory);
        self
    }

    /// Sets preflight-allowed methods.
    #[must_use]
    pub fn allowed_methods(mut self, methods: impl IntoIterator<Item = &'static str>) -> Self {
        self.settings.allowed_methods = methods.into_iter().collect();
        self
    }

    /// Sets preflight-allowed request headers.
    #[must_use]
    pub fn allowed_headers(mut self, headers: impl IntoIterator<Item = &'static str>) -> Self {
        self.settings.allowed_headers = headers.into_iter().collect();
        self
    }

    /// Sets response headers exposed to browser JavaScript.
    #[must_use]
    pub fn exposed_headers(mut self, headers: impl IntoIterator<Item = &'static str>) -> Self {
        self.settings.exposed_headers = headers.into_iter().collect();
        self
    }

    /// Accepts selected non-HTTP schemes while parsing request origins.
    ///
    /// This does not authorize a scheme by itself. The normalized full origin must still match
    /// [`RuntimeCorsPolicy::allowed_origins`].
    #[must_use]
    pub fn additional_origin_schemes(
        mut self,
        schemes: impl IntoIterator<Item = &'static str>,
    ) -> Self {
        self.settings.additional_origin_schemes = schemes.into_iter().collect();
        self
    }
}

impl Clone for RuntimeCorsConfig {
    fn clone(&self) -> Self {
        Self {
            settings: self.settings.clone(),
            policy: Rc::clone(&self.policy),
            exempt_path: Rc::clone(&self.exempt_path),
            map_error: Rc::clone(&self.map_error),
            request_origin: Rc::clone(&self.request_origin),
            rejection_response: Rc::clone(&self.rejection_response),
        }
    }
}

/// Actix runtime CORS middleware.
pub struct RuntimeCors {
    config: RuntimeCorsConfig,
}

impl RuntimeCors {
    /// Creates runtime CORS middleware from a product configuration.
    #[must_use]
    pub fn new(config: RuntimeCorsConfig) -> Self {
        Self { config }
    }
}

impl<S, B> Transform<S, ServiceRequest> for RuntimeCors
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: MessageBody + 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type InitError = ();
    type Transform = RuntimeCorsMiddleware<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ok(RuntimeCorsMiddleware {
            service: Rc::new(service),
            config: self.config.clone(),
        })
    }
}

/// Service wrapper installed by [`RuntimeCors`].
pub struct RuntimeCorsMiddleware<S> {
    service: Rc<S>,
    config: RuntimeCorsConfig,
}

impl<S, B> Service<ServiceRequest> for RuntimeCorsMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: MessageBody + 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let svc = Rc::clone(&self.service);
        let config = self.config.clone();

        Box::pin(async move {
            if (config.exempt_path)(req.path()) {
                return Ok(svc.call(req).await?.map_into_left_body());
            }

            if !req.headers().contains_key(header::ORIGIN) {
                return Ok(svc.call(req).await?.map_into_left_body());
            }
            let policy = (config.policy)(&req)?;
            if !policy.enforces_requests() {
                return Ok(svc.call(req).await?.map_into_left_body());
            }
            let request_origin = (config.request_origin)(&req)?;
            let headers = to_http_headers(req.headers(), CorsMiddlewareErrorKind::InvalidRequest)
                .map_err(|error| (config.map_error)(error))?;
            let decision = crate::cors::evaluate(
                req.method().as_str(),
                &headers,
                request_origin.as_deref(),
                &policy,
                &config.settings,
            )
            .map_err(|error| (config.map_error)(error))?;
            match decision {
                CorsDecision::Pass => Ok(svc.call(req).await?.map_into_left_body()),
                CorsDecision::Reject(reason) => {
                    let mut response = (config.rejection_response)(reason);
                    let mut headers = to_http_headers(
                        response.headers(),
                        CorsMiddlewareErrorKind::InvalidResponse,
                    )
                    .map_err(|error| (config.map_error)(error))?;
                    crate::cors::apply_rejection_headers(&mut headers)
                        .map_err(|error| (config.map_error)(error))?;
                    replace_headers(response.headers_mut(), &headers)
                        .map_err(|error| (config.map_error)(error))?;
                    Ok(req.into_response(response).map_into_right_body())
                }
                CorsDecision::Preflight(headers) => {
                    let mut response = HttpResponse::NoContent().finish();
                    replace_headers(response.headers_mut(), &headers)
                        .map_err(|error| (config.map_error)(error))?;
                    Ok(req.into_response(response).map_into_right_body())
                }
                CorsDecision::Actual(origin) => {
                    let mut response = svc.call(req).await?.map_into_left_body();
                    let mut headers = to_http_headers(
                        response.headers(),
                        CorsMiddlewareErrorKind::InvalidResponse,
                    )
                    .map_err(|error| (config.map_error)(error))?;
                    crate::cors::apply_origin_headers(&mut headers, &policy, &origin)
                        .and_then(|()| {
                            crate::cors::apply_actual_headers(&mut headers, &config.settings)
                        })
                        .map_err(|error| (config.map_error)(error))?;
                    replace_headers(response.headers_mut(), &headers)
                        .map_err(|error| (config.map_error)(error))?;
                    Ok(response)
                }
            }
        })
    }
}

// Actix uses http 0.2; the shared engine and Axum use http 1.
fn to_http_headers(
    headers: &HeaderMap,
    kind: CorsMiddlewareErrorKind,
) -> Result<http::HeaderMap, CorsMiddlewareError> {
    let mut result = http::HeaderMap::new();
    for (name, value) in headers {
        #[expect(
            clippy::map_err_ignore,
            reason = "http's header errors are opaque: they say only that a name or value is \
                      invalid, which the error says"
        )]
        let name = http::HeaderName::from_bytes(name.as_str().as_bytes())
            .map_err(|_| CorsMiddlewareError::new(kind, "invalid header name"))?;
        #[expect(
            clippy::map_err_ignore,
            reason = "http's header errors are opaque: they say only that a name or value is \
                      invalid, which the error says"
        )]
        let value = http::HeaderValue::from_bytes(value.as_bytes())
            .map_err(|_| CorsMiddlewareError::new(kind, "invalid header value"))?;
        result.append(name, value);
    }
    Ok(result)
}

fn replace_headers(
    headers: &mut HeaderMap,
    values: &http::HeaderMap,
) -> Result<(), CorsMiddlewareError> {
    let mut result = HeaderMap::new();
    for (name, value) in values {
        #[expect(
            clippy::map_err_ignore,
            reason = "http's header errors are opaque: they say only that a name or value is \
                      invalid, which the error says"
        )]
        let name = header::HeaderName::from_bytes(name.as_str().as_bytes()).map_err(|_| {
            CorsMiddlewareError::new(
                CorsMiddlewareErrorKind::InvalidResponse,
                "invalid header name",
            )
        })?;
        #[expect(
            clippy::map_err_ignore,
            reason = "http's header errors are opaque: they say only that a name or value is \
                      invalid, which the error says"
        )]
        let value = HeaderValue::from_bytes(value.as_bytes()).map_err(|_| {
            CorsMiddlewareError::new(
                CorsMiddlewareErrorKind::InvalidResponse,
                "invalid header value",
            )
        })?;
        result.append(name, value);
    }
    *headers = result;
    Ok(())
}

#[cfg(test)]
mod tests;
