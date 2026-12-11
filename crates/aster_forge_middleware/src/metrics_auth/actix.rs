//! HTTP Basic authentication for the Prometheus scrape resource.
//!
//! [`MetricsBasicAuthMiddleware`] protects the scrape route mounted by
//! `aster_forge_observability::actix::prometheus_resource` with a static credential from
//! [`MetricsBasicAuthConfig`]. Like the scrape resource reads its `MetricsProvider`, the
//! middleware reads the process-wide [`MetricsBasicAuth`] checker from Actix app data
//! (`web::Data<MetricsBasicAuth>`), so products keep feature-gated registration in their server
//! factory and leave route builders unchanged. Products keep the configuration schema, the realm
//! name and the wiring; this module owns the request parsing, password verification and response
//! contract.
//!
//! Three invariants shape the mechanism:
//!
//! - **One instance per process.** Wrap the checker in `web::Data` once, outside the
//!   `HttpServer::new` factory, and clone that `Data` into each worker. Constructing it inside the
//!   factory multiplies the Argon2 budget by the worker count.
//! - **Independent of login.** The runtime is private to this checker, so scrape traffic and
//!   login traffic cannot exhaust each other's password-work budget.
//! - **Fail closed, never queue.** Verification uses
//!   [`PasswordHashRuntime::try_verify_password`]: the credential is shared by every request, so
//!   an immediate `Busy` reveals nothing about accounts, and a saturated budget answers `401`
//!   instead of queueing an unauthenticated request behind memory-hard work. The permit belongs
//!   to the blocking job, so a dropped HTTP future cannot release capacity early.
//!
//! A missing header, malformed credentials, a wrong username and a wrong password all produce
//! the same empty `401` with `WWW-Authenticate: Basic realm="<realm>"` (a [`MetricsRealm`]) and
//! `Cache-Control: no-store`. The password is verified before the username is compared, so a
//! wrong username costs the same password work as a wrong password. Forwarded responses are
//! also marked `no-store`. When no checker is registered the middleware fails closed with the
//! same `401` (realm `metrics`), because an unprotected scrape route is never the safe default,
//! and warns once per worker (repeats are DEBUG). A saturated budget is capacity, not a fault, and
//! is logged at DEBUG.
//!
//! ```no_run
//! use actix_web::{App, HttpServer, web};
//! use aster_forge_metrics::MetricsBasicAuthConfig;
//! use aster_forge_middleware::metrics_auth::actix::{
//!     MetricsBasicAuth, MetricsBasicAuthMiddleware, MetricsRealm,
//! };
//!
//! // Checked at compile time.
//! const REALM: MetricsRealm = MetricsRealm::new("Example metrics");
//!
//! # async fn run(config: MetricsBasicAuthConfig) -> std::io::Result<()> {
//! // Once per process, outside the worker factory.
//! let scrape_auth = web::Data::new(MetricsBasicAuth::new(config, REALM));
//! HttpServer::new(move || {
//!     App::new().app_data(scrape_auth.clone()).service(
//!         web::resource("/metrics")
//!             // Products mount `aster_forge_observability::actix::prometheus_resource(..)` here.
//!             .route(web::get().to(|| async { "metrics" }))
//!             .wrap(MetricsBasicAuthMiddleware),
//!     )
//! })
//! .bind(("127.0.0.1", 9000))?
//! .run()
//! .await
//! # }
//! ```

use std::cell::Cell;
use std::rc::Rc;

use actix_web::body::{EitherBody, MessageBody};
use actix_web::dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready};
use actix_web::http::header::{self, HeaderMap, HeaderValue};
use actix_web::{Error, HttpRequest, HttpResponse, web};
use aster_forge_auth::credentials::{PasswordHashRuntime, PasswordWorkError};
use aster_forge_metrics::MetricsBasicAuthConfig;
use base64::{Engine, prelude::BASE64_STANDARD};
use futures::future::{LocalBoxFuture, Ready, ok};

/// Largest accepted `Authorization` header value, in bytes.
pub const MAX_AUTHORIZATION_HEADER_LEN: usize = 8192;
/// Largest accepted decoded username, in bytes.
pub const MAX_USERNAME_LEN: usize = 256;
/// Largest accepted decoded password, in bytes.
pub const MAX_PASSWORD_LEN: usize = 4096;

const NO_STORE: &str = "no-store";
/// Challenge used only when no [`MetricsBasicAuth`] is registered, so there is no product realm.
const UNCONFIGURED_CHALLENGE: &str = "Basic realm=\"metrics\"";

/// Whether a request may read metrics ([`MetricsBasicAuth::authorize`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a refused scrape is answered with 401"]
pub enum ScrapeAccess {
    /// Authentication is off, or the request carries the configured credentials.
    Allowed,
    /// The credentials are missing, malformed or wrong, or could not be verified now.
    Refused,
}

/// Process-wide Basic authentication checker for the scrape route.
///
/// Register one instance as `web::Data<MetricsBasicAuth>`; see the [module documentation](self)
/// for the construction contract. The credential snapshot is bound at construction, so rotating
/// it requires a new instance.
pub struct MetricsBasicAuth {
    config: MetricsBasicAuthConfig,
    runtime: PasswordHashRuntime,
    challenge: HeaderValue,
}

impl std::fmt::Debug for MetricsBasicAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MetricsBasicAuth")
            .field("config", &self.config)
            .field("challenge", &self.challenge)
            .finish_non_exhaustive()
    }
}

impl MetricsBasicAuth {
    /// Creates a checker bound to `config`, answering challenges with `realm`.
    ///
    /// A disabled `config` makes the middleware a passthrough that still marks responses
    /// `no-store`, so products can mount it unconditionally. The configuration itself is
    /// validated by the product's `ObservabilityConfig` validation, not here.
    ///
    /// # Panics
    ///
    /// Never: a [`MetricsRealm`] is printable ASCII without quotes, which a header value accepts.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "a MetricsRealm is printable ASCII without quotes, which a header value accepts"
    )]
    pub fn new(config: MetricsBasicAuthConfig, realm: MetricsRealm) -> Self {
        let challenge = HeaderValue::from_str(&format!("Basic realm=\"{}\"", realm.as_str()))
            .expect("a MetricsRealm is a valid header value");
        Self {
            config,
            runtime: PasswordHashRuntime::default(),
            challenge,
        }
    }

    /// Returns whether requests must carry valid credentials.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    /// Whether `request` may read metrics.
    ///
    /// Disabled authentication authorizes every request without parsing its headers. Otherwise
    /// the request needs exactly one well-formed `Authorization: Basic` header whose password
    /// verifies against the configured hash and whose username matches. A saturated password
    /// budget or any verification failure denies the request.
    #[expect(
        clippy::future_not_send,
        reason = "an actix handler step: `HttpRequest` is `!Send`, and actix runs each request on \
                  its own worker thread"
    )]
    pub async fn authorize(&self, request: &HttpRequest) -> ScrapeAccess {
        if !self.config.enabled {
            return ScrapeAccess::Allowed;
        }
        let Some(credentials) = BasicCredentials::parse(request.headers()) else {
            return ScrapeAccess::Refused;
        };
        // Password first: a wrong username must cost the same Argon2 work as a wrong password.
        match self
            .runtime
            .try_verify_password(&credentials.password, &self.config.password_hash)
            .await
        {
            Ok(verification) => {
                let username_matches = aster_forge_crypto::constant_time_eq(
                    credentials.username.as_bytes(),
                    self.config.username.as_bytes(),
                );
                if verification.is_valid() && username_matches {
                    ScrapeAccess::Allowed
                } else {
                    ScrapeAccess::Refused
                }
            }
            Err(PasswordWorkError::Busy) => {
                // Capacity, not a fault: a scrape burst saturates the budget by design.
                aster_forge_logging::debug!(
                    reason = "password_budget_saturated",
                    "metrics scrape rejected: basic-auth password budget is saturated; \
                     intermittent 401s during a burst are capacity, not a credential change"
                );
                ScrapeAccess::Refused
            }
            Err(error) => {
                aster_forge_logging::warn!(
                    error = &error as &dyn std::error::Error,
                    "metrics scrape rejected: password verification failed"
                );
                ScrapeAccess::Refused
            }
        }
    }

    fn unauthorized(&self) -> HttpResponse {
        unauthorized(self.challenge.clone())
    }
}

fn unauthorized(challenge: HeaderValue) -> HttpResponse {
    HttpResponse::Unauthorized()
        .insert_header((header::WWW_AUTHENTICATE, challenge))
        .insert_header((header::CACHE_CONTROL, NO_STORE))
        .finish()
}

/// Decoded `user:password` pair from one `Authorization: Basic` header, split at the first `:`.
struct BasicCredentials {
    username: String,
    password: String,
}

impl BasicCredentials {
    /// Parses exactly one `Authorization` header with a case-insensitive `Basic` scheme followed
    /// by one or more spaces.
    ///
    /// Duplicate headers, oversized values, invalid Base64, non-UTF-8 payloads, a missing `:`
    /// separator, oversized fields and control characters are rejected before any password work.
    fn parse(headers: &HeaderMap) -> Option<Self> {
        let (scheme, encoded) = single_bounded_authorization(headers)?
            .to_str()
            .ok()?
            .split_once(' ')?;
        // RFC 9110 allows `1*SP` between the scheme and the token.
        let encoded = encoded.trim_start_matches(' ');
        if !scheme.eq_ignore_ascii_case("Basic") || encoded.is_empty() {
            return None;
        }
        let mut decoded = String::from_utf8(BASE64_STANDARD.decode(encoded).ok()?).ok()?;
        let (username, password) = decoded.split_once(':')?;
        if username.len() > MAX_USERNAME_LEN
            || password.len() > MAX_PASSWORD_LEN
            || username.chars().any(char::is_control)
            || password.chars().any(char::is_control)
        {
            return None;
        }
        let username_len = username.len();
        let password = password.to_owned();
        // The username is the prefix before the `:`, so the cut is a character boundary.
        decoded.truncate(username_len);
        Some(Self {
            username: decoded,
            password,
        })
    }
}

/// Returns the only `Authorization` value when it is within [`MAX_AUTHORIZATION_HEADER_LEN`].
fn single_bounded_authorization(headers: &HeaderMap) -> Option<&HeaderValue> {
    let mut values = headers.get_all(header::AUTHORIZATION);
    let value = values.next()?;
    if values.next().is_some() || value.len() > MAX_AUTHORIZATION_HEADER_LEN {
        return None;
    }
    Some(value)
}

/// Actix middleware that gates a resource on the registered `web::Data<MetricsBasicAuth>`.
///
/// Rejected requests never reach the wrapped service; forwarded responses are forced to
/// `Cache-Control: no-store`.
#[derive(Debug, Clone, Copy, Default)]
pub struct MetricsBasicAuthMiddleware;

impl<S, B> Transform<S, ServiceRequest> for MetricsBasicAuthMiddleware
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: MessageBody + 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type InitError = ();
    type Transform = MetricsBasicAuthService<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ok(MetricsBasicAuthService {
            service: Rc::new(service),
            unregistered_warned: Cell::new(false),
        })
    }
}

/// Service wrapper installed by [`MetricsBasicAuthMiddleware`].
pub struct MetricsBasicAuthService<S> {
    service: Rc<S>,
    /// Whether this worker already warned that no checker is registered: the misconfiguration
    /// is fixed, so it warns once per worker and repeats at DEBUG.
    unregistered_warned: Cell<bool>,
}

impl<S, B> Service<ServiceRequest> for MetricsBasicAuthService<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: MessageBody + 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, request: ServiceRequest) -> Self::Future {
        let service = Rc::clone(&self.service);
        let auth = request.app_data::<web::Data<MetricsBasicAuth>>().cloned();
        if auth.is_none() {
            if self.unregistered_warned.replace(true) {
                aster_forge_logging::debug!(
                    "metrics scrape rejected: no MetricsBasicAuth is registered in app data"
                );
            } else {
                aster_forge_logging::warn!(
                    "metrics scrape rejected: no MetricsBasicAuth is registered in app data"
                );
            }
        }
        Box::pin(async move {
            let Some(auth) = auth else {
                return Ok(request
                    .into_response(unauthorized(HeaderValue::from_static(
                        UNCONFIGURED_CHALLENGE,
                    )))
                    .map_into_right_body());
            };
            if auth.authorize(request.request()).await == ScrapeAccess::Refused {
                return Ok(request
                    .into_response(auth.unauthorized())
                    .map_into_right_body());
            }
            let mut response = service.call(request).await?.map_into_left_body();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
            Ok(response)
        })
    }
}

mod realm;

pub use realm::MetricsRealm;

#[cfg(test)]
mod tests;
