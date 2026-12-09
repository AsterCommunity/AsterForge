//! Dynamic CORS using the same policy/validation/header engine as Actix.
use crate::cors::{CorsDecision, CorsSettings};
use crate::cors::{CorsMiddlewareError, CorsRejection, RuntimeCorsPolicy};
use axum::{
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use http::{StatusCode, header};
use std::sync::Arc;

type PolicyResolver =
    dyn Fn(&Request) -> Result<Arc<RuntimeCorsPolicy>, Box<Response>> + Send + Sync;
type ExemptPredicate = dyn Fn(&str) -> bool + Send + Sync;
type ErrorMapper = dyn Fn(CorsMiddlewareError) -> Response + Send + Sync;
type OriginResolver = dyn Fn(&Request) -> Result<Option<String>, Box<Response>> + Send + Sync;
type RejectionResponse = dyn Fn(CorsRejection) -> Response + Send + Sync;

/// State for `from_fn_with_state(config, runtime_cors)`. No CORS policy is enabled implicitly.
#[derive(Clone)]
pub struct RuntimeCorsConfig {
    settings: CorsSettings,
    policy: Arc<PolicyResolver>,
    exempt_path: Arc<ExemptPredicate>,
    map_error: Arc<ErrorMapper>,
    request_origin: Arc<OriginResolver>,
    rejection_response: Arc<RejectionResponse>,
}

impl RuntimeCorsConfig {
    /// Supplies dynamic product policy, exempt paths, and classified error mapping.
    ///
    /// `policy` runs for every request that carries an `Origin` header outside `exempt_path`,
    /// never for the others. It hands out the current policy, already parsed: keep it in an
    /// `aster_forge_config::system::DerivedConfig`, so a setting is parsed, and an invalid one logged,
    /// once per change.
    pub fn new<P, X, M>(policy: P, exempt_path: X, map_error: M) -> Self
    where
        P: Fn(&Request) -> Result<Arc<RuntimeCorsPolicy>, Box<Response>> + Send + Sync + 'static,
        X: Fn(&str) -> bool + Send + Sync + 'static,
        M: Fn(CorsMiddlewareError) -> Response + Send + Sync + 'static,
    {
        Self {
            settings: CorsSettings::default(),
            policy: Arc::new(policy),
            exempt_path: Arc::new(exempt_path),
            map_error: Arc::new(map_error),
            request_origin: Arc::new(|_| Ok(None)),
            rejection_response: Arc::new(|_| StatusCode::FORBIDDEN.into_response()),
        }
    }

    /// Overrides the default empty 403 for policy denials, without invoking the handler.
    ///
    /// Products own the status, body and non-CORS headers. Forge removes CORS grant headers and
    /// merges the required `Vary` fields. Invalid response headers go to the error mapper.
    /// Request parsing and preflight/actual response errors use the error mapper instead.
    #[must_use]
    pub fn rejection_response<F>(mut self, factory: F) -> Self
    where
        F: Fn(CorsRejection) -> Response + Send + Sync + 'static,
    {
        self.rejection_response = Arc::new(factory);
        self
    }

    /// Provides a normalized, product-trusted request origin for same-origin bypass.
    /// The default `None` disables bypass; raw Host/Forwarded headers are never trusted implicitly.
    #[must_use]
    pub fn request_origin<R>(mut self, resolver: R) -> Self
    where
        R: Fn(&Request) -> Result<Option<String>, Box<Response>> + Send + Sync + 'static,
    {
        self.request_origin = Arc::new(resolver);
        self
    }

    /// Sets preflight methods.
    #[must_use]
    pub fn allowed_methods(mut self, methods: impl IntoIterator<Item = &'static str>) -> Self {
        self.settings.allowed_methods = methods.into_iter().collect();
        self
    }
    /// Sets allowed request headers; matching ignores name case.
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
    /// Adds origin schemes to parsing; full origins must still match the policy.
    #[must_use]
    pub fn additional_origin_schemes(
        mut self,
        schemes: impl IntoIterator<Item = &'static str>,
    ) -> Self {
        self.settings.additional_origin_schemes = schemes.into_iter().collect();
        self
    }
}

/// Enforces a freshly resolved policy per cross-origin request, including preflight.
pub async fn runtime_cors(
    State(config): State<RuntimeCorsConfig>,
    request: Request,
    next: Next,
) -> Response {
    if (config.exempt_path)(request.uri().path()) || !request.headers().contains_key(header::ORIGIN)
    {
        return next.run(request).await;
    }
    let policy = match (config.policy)(&request) {
        Ok(policy) => policy,
        Err(response) => return *response,
    };
    if !policy.enforces_requests() {
        return next.run(request).await;
    }
    let origin = match (config.request_origin)(&request) {
        Ok(origin) => origin,
        Err(response) => return *response,
    };
    let decision = crate::cors::evaluate(
        request.method().as_str(),
        request.headers(),
        origin.as_deref(),
        &policy,
        &config.settings,
    );
    match decision {
        Err(error) => (config.map_error)(error),
        Ok(CorsDecision::Pass) => next.run(request).await,
        Ok(CorsDecision::Reject(reason)) => {
            let mut response = (config.rejection_response)(reason);
            match crate::cors::apply_rejection_headers(response.headers_mut()) {
                Ok(()) => response,
                Err(error) => (config.map_error)(error),
            }
        }
        Ok(CorsDecision::Preflight(headers)) => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            *response.headers_mut() = headers;
            response
        }
        Ok(CorsDecision::Actual(origin)) => {
            let mut response = next.run(request).await;
            let result =
                crate::cors::apply_origin_headers(response.headers_mut(), &policy, &origin)
                    .and_then(|()| {
                        crate::cors::apply_actual_headers(response.headers_mut(), &config.settings)
                    });
            match result {
                Ok(()) => response,
                Err(error) => (config.map_error)(error),
            }
        }
    }
}

#[cfg(test)]
mod tests;
