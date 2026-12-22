use super::{CorsMiddlewareError, CorsMiddlewareErrorKind, CorsRejection, RuntimeCorsPolicy};
use http::{HeaderMap, HeaderValue, header};
use std::collections::BTreeSet;
/// Static CORS method/header lists; runtime origin policy is resolved per request.
#[derive(Clone, Default)]
pub(crate) struct CorsSettings {
    pub allowed_methods: Vec<&'static str>,
    pub allowed_headers: Vec<&'static str>,
    pub exposed_headers: Vec<&'static str>,
    pub additional_origin_schemes: Vec<&'static str>,
}

pub(crate) enum CorsDecision {
    Pass,
    Reject(CorsRejection),
    Preflight(HeaderMap),
    Actual(String),
}

pub(crate) fn evaluate(
    method: &str,
    headers: &HeaderMap,
    policy: &RuntimeCorsPolicy,
    config: &CorsSettings,
) -> Result<CorsDecision, CorsMiddlewareError> {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return Ok(CorsDecision::Pass);
    };
    if !policy.enforces_requests() {
        return Ok(CorsDecision::Pass);
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "http's `ToStrError` is opaque, and the origin parser's error adds nothing a \
                  caller branches on; the request's value never reaches the error (R1)"
    )]
    let origin = origin.to_str().map_err(|_| {
        CorsMiddlewareError::new(
            CorsMiddlewareErrorKind::InvalidRequest,
            "invalid Origin header",
        )
    })?;
    #[expect(
        clippy::map_err_ignore,
        reason = "http's `ToStrError` is opaque, and the origin parser's error adds nothing a \
                  caller branches on; the request's value never reaches the error (R1)"
    )]
    let origin = aster_forge_utils::url::normalize_origin_with_additional_schemes(
        origin,
        aster_forge_utils::url::OriginWildcard::Refused,
        &config.additional_origin_schemes,
    )
    .map_err(|_| {
        CorsMiddlewareError::new(
            CorsMiddlewareErrorKind::InvalidRequest,
            "invalid Origin header",
        )
    })?;
    // The product's own pages pass without a policy match: one of its configured public
    // origins, never a comparison with the request's `Host`, which the client chooses.
    if policy.public_origins.contains(&origin) {
        return Ok(CorsDecision::Pass);
    }
    if !policy.allows_origin(&origin) {
        return Ok(rejected(CorsRejection::OriginNotAllowed));
    }
    if method == "OPTIONS" && headers.contains_key(header::ACCESS_CONTROL_REQUEST_METHOD) {
        let allowed_method = headers
            .get(header::ACCESS_CONTROL_REQUEST_METHOD)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|method| config.allowed_methods.contains(&method));
        if !allowed_method {
            return Ok(rejected(CorsRejection::MethodNotAllowed));
        }
        if !requested_headers_are_allowed(headers, config)? {
            return Ok(rejected(CorsRejection::HeadersNotAllowed));
        }
        let mut response = HeaderMap::new();
        apply_origin_headers(&mut response, policy, &origin)?;
        apply_preflight_headers(&mut response, policy, config)?;
        return Ok(CorsDecision::Preflight(response));
    }
    // `Actual` is the only decision that runs the handler and grants CORS headers, so an
    // invalid policy is refused here, before the handler runs: a policy that would reflect
    // any origin with credentials must not let the endpoint's side effects happen while the
    // grant is withheld on the response path. Decisions that never grant keep their current
    // behavior (Pass and Reject answer without a grant, preflight is answered here without a
    // handler), and the response-path check in `apply_origin_headers` stays as the second
    // gate.
    policy.validate()?;
    Ok(CorsDecision::Actual(origin))
}

/// A policy rejection, logged at DEBUG with its reason only: never the Origin value.
fn rejected(reason: CorsRejection) -> CorsDecision {
    aster_forge_logging::debug!(reason = reason.as_str(), "CORS refused the request");
    CorsDecision::Reject(reason)
}
fn requested_headers_are_allowed(
    headers: &HeaderMap,
    config: &CorsSettings,
) -> Result<bool, CorsMiddlewareError> {
    let Some(request_headers) = headers.get(header::ACCESS_CONTROL_REQUEST_HEADERS) else {
        return Ok(true);
    };

    #[expect(
        clippy::map_err_ignore,
        reason = "http's header errors are opaque: they say only that a name or value is invalid, \
                  which the error says"
    )]
    let request_headers = request_headers.to_str().map_err(|_| {
        CorsMiddlewareError::new(
            CorsMiddlewareErrorKind::InvalidRequest,
            "invalid Access-Control-Request-Headers",
        )
    })?;

    // Requested header names are lowercased before comparison (browsers send
    // them that way), so the configured names must be normalized too —
    // otherwise a configured "Content-Type" would never match a preflight.
    let allowed_headers = config
        .allowed_headers
        .iter()
        .map(|header| header.to_ascii_lowercase())
        .collect::<BTreeSet<String>>();

    for requested in request_headers.split(',') {
        let requested = requested.trim().to_ascii_lowercase();
        if requested.is_empty() {
            continue;
        }

        let parsed: Result<header::HeaderName, _> = requested.parse();
        if parsed.is_err() {
            return Err(CorsMiddlewareError::new(
                CorsMiddlewareErrorKind::InvalidRequest,
                "invalid Access-Control-Request-Headers",
            ));
        }

        if !allowed_headers.contains(requested.as_str()) {
            return Ok(false);
        }
    }

    Ok(true)
}

pub(crate) fn apply_origin_headers(
    headers: &mut HeaderMap,
    policy: &RuntimeCorsPolicy,
    origin: &str,
) -> Result<(), CorsMiddlewareError> {
    // Every CORS grant, preflight and actual, flows through here: an invalid policy fails
    // closed (no grant headers, the error to the product's mapper), whatever its resolver
    // handed out. `validate` is also the product's fail-fast check at configuration parse.
    policy.validate()?;
    if !headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN) {
        let value = if policy.sends_wildcard_origin() {
            HeaderValue::from_static("*")
        } else {
            header_value(origin, "failed to serialize Access-Control-Allow-Origin")?
        };

        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }

    if !policy.allow_credentials {
        headers.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
    }
    if policy.allow_credentials && !headers.contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS) {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
    }

    ensure_vary(headers, "Origin")?;
    Ok(())
}

fn apply_preflight_headers(
    headers: &mut HeaderMap,
    policy: &RuntimeCorsPolicy,
    config: &CorsSettings,
) -> Result<(), CorsMiddlewareError> {
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        header_value(
            &config.allowed_methods.join(", "),
            "failed to serialize Access-Control-Allow-Methods",
        )?,
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        header_value(
            &config.allowed_headers.join(", "),
            "failed to serialize Access-Control-Allow-Headers",
        )?,
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        header_value(
            &policy.max_age_secs.to_string(),
            "failed to serialize Access-Control-Max-Age",
        )?,
    );
    ensure_vary(headers, "Access-Control-Request-Method")?;
    ensure_vary(headers, "Access-Control-Request-Headers")?;
    Ok(())
}

pub(crate) fn apply_actual_headers(
    headers: &mut HeaderMap,
    config: &CorsSettings,
) -> Result<(), CorsMiddlewareError> {
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        header_value(
            &config.exposed_headers.join(", "),
            "failed to serialize Access-Control-Expose-Headers",
        )?,
    );
    Ok(())
}

/// Adds `Vary: Origin` to a response that passed without a CORS grant. The same URL answers
/// differently for an allowed origin (CORS headers or rejection), so a shared cache must key on
/// `Origin` even when this request got none.
pub(crate) fn apply_pass_headers(headers: &mut HeaderMap) -> Result<(), CorsMiddlewareError> {
    ensure_vary(headers, "Origin")
}

/// Keeps product response headers while ensuring a denied request receives no CORS grant.
pub(crate) fn apply_rejection_headers(headers: &mut HeaderMap) -> Result<(), CorsMiddlewareError> {
    for name in [
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        header::ACCESS_CONTROL_ALLOW_METHODS,
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        header::ACCESS_CONTROL_MAX_AGE,
    ] {
        headers.remove(name);
    }
    for name in [
        "Origin",
        "Access-Control-Request-Method",
        "Access-Control-Request-Headers",
    ] {
        ensure_vary(headers, name)?;
    }
    Ok(())
}

fn ensure_vary(headers: &mut HeaderMap, value: &str) -> Result<(), CorsMiddlewareError> {
    let mut values = std::collections::BTreeMap::new();
    for existing in headers.get_all(header::VARY) {
        #[expect(
            clippy::map_err_ignore,
            reason = "http's header errors are opaque: they say only that a name or value is \
                      invalid, which the error says"
        )]
        let existing = existing.to_str().map_err(|_| {
            CorsMiddlewareError::new(
                CorsMiddlewareErrorKind::InvalidResponse,
                "invalid Vary header",
            )
        })?;
        for item in existing
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            values
                .entry(item.to_ascii_lowercase())
                .or_insert_with(|| item.to_string());
        }
    }
    if values.contains_key("*") {
        return Ok(());
    }
    values
        .entry(value.to_ascii_lowercase())
        .or_insert_with(|| value.to_string());
    let joined = values.into_values().collect::<Vec<_>>().join(", ");
    headers.insert(
        header::VARY,
        header_value(&joined, "failed to serialize Vary header")?,
    );
    Ok(())
}

fn header_value(
    value: &str,
    error_message: &'static str,
) -> Result<HeaderValue, CorsMiddlewareError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "http's `InvalidHeaderValue` is opaque: it says only that the value is invalid, \
                  which the error says"
    )]
    let value = HeaderValue::from_str(value).map_err(|_| {
        CorsMiddlewareError::new(CorsMiddlewareErrorKind::InvalidResponse, error_message)
    })?;
    Ok(value)
}
