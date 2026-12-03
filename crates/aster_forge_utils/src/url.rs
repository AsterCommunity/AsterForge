//! URL and origin normalization helpers.
//!
//! This module contains product-neutral URL rules shared by Aster services. It normalizes HTTP
//! origins for CORS and public-site matching, validates HTTP base URLs used by integrations, and
//! exposes small predicates for OAuth-style redirect and endpoint checks. Callers still decide
//! whether failures are configuration errors, validation errors, or domain-specific errors.

use std::cell::Cell;

use http::Uri;
use url::{SyntaxViolation, Url};

use crate::{Result, UtilsError, net::is_loopback_host};

/// Options for [`normalize_http_base_url`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpBaseUrlOptions {
    /// Whether empty input should return `None`.
    pub allow_empty: bool,
    /// Whether query strings and fragments should be rejected.
    pub forbid_query_fragment: bool,
}

impl HttpBaseUrlOptions {
    /// Creates options for a required base URL without query or fragment components.
    #[must_use]
    pub const fn required_without_query_fragment() -> Self {
        Self {
            allow_empty: false,
            forbid_query_fragment: true,
        }
    }

    /// Creates options for an optional base URL without query or fragment components.
    #[must_use]
    pub const fn optional_without_query_fragment() -> Self {
        Self {
            allow_empty: true,
            forbid_query_fragment: true,
        }
    }
}

/// Returns whether `url` uses `http` or `https`.
#[must_use]
pub fn has_http_scheme(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// Parses a URL and maps parser failures into [`UtilsError`].
///
/// The parser requires an absolute URL. The `context` is included verbatim in the error message so
/// callers can name the field or operation that supplied the value, then map [`UtilsError`] into
/// their own validation or configuration error category at the application boundary.
///
/// # Errors
///
/// Returns an error when `value` is not an absolute URL accepted by [`Url::parse`].
pub fn parse_url(value: &str, context: &str) -> Result<Url> {
    Url::parse(value).map_err(|error| UtilsError::invalid_value(format!("{context}: {error}")))
}

/// Returns whether `url` is HTTPS or an HTTP loopback URL.
///
/// This is useful for development-friendly security checks where plain HTTP is accepted only for
/// localhost and loopback IP addresses.
pub fn is_https_or_loopback_http(url: &Url) -> bool {
    url.scheme() == "https"
        || (url.scheme() == "http" && url.host_str().is_some_and(is_loopback_host))
}

/// Parses an absolute URL and maps parser failures into [`UtilsError`].
///
/// # Errors
///
/// Returns an error when `value` is not an absolute URL accepted by [`Url::parse`].
pub fn parse_absolute_url(value: &str, label: &str) -> Result<Url> {
    Url::parse(value).map_err(|error| {
        UtilsError::invalid_value(format!("{label} must be an absolute URL: {error}"))
    })
}

/// Parses an absolute base URL and injects raw credentials through [`Url`] setters.
///
/// `base_url` must include a host and must not already contain userinfo. The raw username and
/// password are never trimmed or interpolated into a string, so reserved characters are encoded
/// exactly once by the URL implementation. Passing `None` for the username with a password is the
/// password-only form used by Redis.
///
/// The returned URL contains credentials. Callers must keep it out of logs, debug output, health
/// details, and error context.
///
/// # Errors
///
/// Returns an error when `base_url` is invalid, has no authority host, cannot be a base URL,
/// already contains userinfo, or does not support the requested username or password components.
pub fn url_with_credentials(
    base_url: &str,
    username: Option<&str>,
    password: Option<&str>,
    context: &str,
) -> Result<Url> {
    let has_explicit_userinfo = Cell::new(false);
    let record_syntax_violation = |violation| {
        if violation == SyntaxViolation::EmbeddedCredentials {
            has_explicit_userinfo.set(true);
        }
    };
    let mut url = Url::options()
        .syntax_violation_callback(Some(&record_syntax_violation))
        .parse(base_url)
        .map_err(|error| {
            UtilsError::invalid_value(format!("{context} must be an absolute URL: {error}"))
        })?;
    if url.host_str().is_none_or(str::is_empty) || url.cannot_be_a_base() {
        return Err(UtilsError::invalid_value(format!(
            "{context} must include an authority host for credentials"
        )));
    }

    if has_explicit_userinfo.get() || !url.username().is_empty() || url.password().is_some() {
        return Err(UtilsError::invalid_value(format!(
            "{context} must not already include userinfo"
        )));
    }

    if username.is_none() && password.is_none() {
        return Ok(url);
    }

    // `Url` percent-encodes userinfo but leaves `%` itself alone, so a raw `%2F` would decode to
    // `/`. Escaping `%` first makes every raw value round-trip exactly.
    let username = username.map(|value| value.replace('%', "%25"));
    let password = password.map(|value| value.replace('%', "%25"));
    url.set_username(username.as_deref().unwrap_or_default())
        .map_err(|()| {
            UtilsError::invalid_value(format!("{context} does not support username credentials"))
        })?;
    url.set_password(password.as_deref()).map_err(|()| {
        UtilsError::invalid_value(format!("{context} does not support password credentials"))
    })?;
    Ok(url)
}

/// Parses a required absolute HTTP or HTTPS URL with a host.
///
/// Paths, queries, and fragments are preserved. This is intended for ordinary
/// navigation or redirect targets rather than base URLs used for path joining.
///
/// # Errors
///
/// Returns an error when the value is empty, is not an absolute URL, does not use HTTP(S), or has
/// no host.
pub fn parse_http_url(value: &str, label: &str) -> Result<Url> {
    let normalized = value.trim();
    if normalized.is_empty() {
        return Err(UtilsError::invalid_value(format!(
            "{label} cannot be empty"
        )));
    }

    let parsed = parse_absolute_url(normalized, label)?;
    if !has_http_scheme(&parsed) || parsed.host_str().is_none() {
        return Err(UtilsError::invalid_value(format!(
            "{label} must use http or https and include a host"
        )));
    }
    Ok(parsed)
}

/// Normalizes an HTTP base URL.
///
/// Surrounding whitespace and trailing slashes are removed before parsing. The URL must be absolute,
/// use `http` or `https`, and include a host. When `options.forbid_query_fragment` is set, query
/// strings and fragments are rejected so callers can safely append paths.
///
/// # Errors
///
/// Returns an error when a required value is empty, the URL is invalid or lacks an HTTP(S) host,
/// or query and fragment components are present while forbidden by `options`.
pub fn normalize_http_base_url(
    value: &str,
    label: &str,
    options: HttpBaseUrlOptions,
) -> Result<Option<String>> {
    let normalized = value.trim().trim_end_matches('/').to_string();
    if normalized.is_empty() {
        if options.allow_empty {
            return Ok(None);
        }
        return Err(UtilsError::invalid_value(format!(
            "{label} cannot be empty"
        )));
    }

    let parsed = Url::parse(&normalized).map_err(|error| {
        UtilsError::invalid_value(format!(
            "{label} must be an absolute http/https URL: {error}"
        ))
    })?;
    if !has_http_scheme(&parsed) || parsed.host_str().is_none() {
        return Err(UtilsError::invalid_value(format!(
            "{label} must use http or https and include a host"
        )));
    }
    if options.forbid_query_fragment && (parsed.query().is_some() || parsed.fragment().is_some()) {
        return Err(UtilsError::invalid_value(format!(
            "{label} cannot include query or fragment"
        )));
    }

    Ok(Some(normalized))
}

/// Normalizes an HTTP origin for CORS and public-site comparisons.
///
/// The returned value is lowercase `scheme://authority`. Paths other than `/`, query strings,
/// fragments, and userinfo are rejected. When `allow_wildcard` is true, `*` is returned unchanged.
///
/// # Errors
///
/// Returns an error when the origin is empty, malformed, lacks an HTTP(S) scheme or authority, or
/// contains userinfo, a query, or a non-root path.
pub fn normalize_origin(origin: &str, allow_wildcard: bool) -> Result<String> {
    normalize_origin_with_additional_schemes(origin, allow_wildcard, &[])
}

/// Normalizes an origin while accepting explicitly selected non-HTTP schemes.
///
/// Additional schemes only affect syntax validation. Callers must still apply their own exact
/// origin allowlist; accepting a scheme here does not authorize every origin using that scheme.
///
/// # Errors
///
/// Returns an error when the origin is empty or malformed, its scheme is not HTTP(S) or listed in
/// `additional_schemes`, it has no authority, or it contains userinfo, a query, or a non-root path.
pub fn normalize_origin_with_additional_schemes(
    origin: &str,
    allow_wildcard: bool,
    additional_schemes: &[&str],
) -> Result<String> {
    let trimmed = origin.trim();
    if trimmed.is_empty() {
        return Err(UtilsError::invalid_value("origin cannot be empty"));
    }

    if allow_wildcard && trimmed == "*" {
        return Ok("*".to_string());
    }

    let uri: Uri = trimmed
        .parse()
        .map_err(|_| UtilsError::invalid_value(format!("invalid origin '{trimmed}'")))?;

    let scheme = uri.scheme_str().ok_or_else(|| {
        UtilsError::invalid_value(format!(
            "origin must include http:// or https://: '{trimmed}'"
        ))
    })?;

    if scheme != "http" && scheme != "https" && !additional_schemes.contains(&scheme) {
        return Err(UtilsError::invalid_value(format!(
            "origin scheme is not supported: '{trimmed}'"
        )));
    }

    let authority = uri.authority().ok_or_else(|| {
        UtilsError::invalid_value(format!("origin must include a host: '{trimmed}'"))
    })?;

    if authority.as_str().contains('@') {
        return Err(UtilsError::invalid_value(format!(
            "origin must not include userinfo: '{trimmed}'"
        )));
    }

    if uri.path_and_query().and_then(|pq| pq.query()).is_some() {
        return Err(UtilsError::invalid_value(format!(
            "origin must not include query parameters: '{trimmed}'"
        )));
    }

    let path = uri.path();
    if !path.is_empty() && path != "/" {
        return Err(UtilsError::invalid_value(format!(
            "origin must not include a path: '{trimmed}'"
        )));
    }

    Ok(format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        authority.as_str().to_ascii_lowercase()
    ))
}

/// Parses a JSON array of public site origins.
///
/// Empty input is rejected because a public-site URL configuration value should either be absent
/// at the product layer or contain an explicit JSON array. Empty strings inside the array are
/// ignored so operators can clean up accidental blank entries without blocking the whole value.
///
/// # Errors
///
/// Returns an error when the input is empty or is not a JSON array of strings.
pub fn parse_public_site_origin_entries(value: &str) -> Result<Vec<String>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(UtilsError::invalid_value(
            "public_site_url must be a JSON array of origins",
        ));
    }

    let entries = serde_json::from_str::<Vec<String>>(trimmed).map_err(|error| {
        UtilsError::invalid_value(format!(
            "public_site_url must be a JSON array of origins: {error}"
        ))
    })?;

    Ok(entries
        .into_iter()
        .map(|origin| origin.trim().to_string())
        .filter(|origin| !origin.is_empty())
        .collect())
}

/// Normalizes a public site origin.
///
/// Public-site origins intentionally reject wildcards because they are used for selecting concrete
/// callback, CSRF, and frontend URLs.
///
/// # Errors
///
/// Returns an error for wildcard input or any origin rejected by [`normalize_origin`].
pub fn normalize_public_site_origin(origin: &str) -> Result<String> {
    if origin.trim() == "*" {
        return Err(UtilsError::invalid_value(
            "public_site_url does not support wildcard origins",
        ));
    }

    normalize_origin(origin, false).map_err(|error| {
        UtilsError::invalid_value(format!(
            "invalid public_site_url origin '{origin}': {error}"
        ))
    })
}

/// Parses, normalizes, and de-duplicates configured public site origins while preserving order.
///
/// # Errors
///
/// Returns an error when the value is not a JSON string array or any non-blank entry is not a valid
/// concrete public-site origin.
pub fn parse_public_site_origins(value: &str) -> Result<Vec<String>> {
    let mut origins = Vec::new();
    for origin in parse_public_site_origin_entries(value)? {
        let normalized = normalize_public_site_origin(&origin)?;
        if !origins.contains(&normalized) {
            origins.push(normalized);
        }
    }

    Ok(origins)
}

/// Normalizes a public-site URL config value into canonical JSON.
///
/// # Errors
///
/// Returns an error when origin parsing or normalization fails, or when the normalized origin list
/// cannot be serialized.
pub fn normalize_public_site_origins_config_value(value: &str) -> Result<String> {
    let origins = parse_public_site_origins(value)?;
    serde_json::to_string(&origins).map_err(|error| {
        UtilsError::invalid_value(format!(
            "failed to serialize public_site_url origins: {error}"
        ))
    })
}

/// Parses runtime public-site origins, ignoring invalid entries individually.
///
/// The `on_invalid` callback receives invalid entries or whole-value parse failures so product
/// crates can log with their own config key and context.
pub fn runtime_public_site_origins_with<F>(value: Option<&str>, mut on_invalid: F) -> Vec<String>
where
    F: FnMut(Option<&str>, &UtilsError),
{
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Vec::new();
    };

    let entries = match parse_public_site_origin_entries(value) {
        Ok(entries) => entries,
        Err(error) => {
            on_invalid(None, &error);
            return Vec::new();
        }
    };

    let mut origins = Vec::new();
    for origin in entries {
        match normalize_public_site_origin(&origin) {
            Ok(normalized) => {
                if !origins.contains(&normalized) {
                    origins.push(normalized);
                }
            }
            Err(error) => on_invalid(Some(&origin), &error),
        }
    }

    origins
}

/// Selects the configured public-site origin that matches the current request, falling back to the
/// first configured origin.
#[must_use]
pub fn public_site_origin_for_request(
    origins: &[String],
    scheme: &str,
    host: &str,
) -> Option<String> {
    if origins.is_empty() {
        return None;
    }

    let request_origin = normalize_origin(&format!("{scheme}://{host}"), false).ok();
    if let Some(request_origin) = request_origin
        && origins.iter().any(|origin| origin == &request_origin)
    {
        return Some(request_origin);
    }

    origins.first().cloned()
}

/// Joins an origin and an application path.
#[must_use]
pub fn join_origin_and_path(base: &str, path: &str) -> String {
    let normalized_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };

    format!("{base}{normalized_path}")
}

#[cfg(test)]
mod tests {
    use super::{
        HttpBaseUrlOptions, has_http_scheme, is_https_or_loopback_http, normalize_http_base_url,
        normalize_origin, normalize_public_site_origins_config_value, parse_absolute_url,
        parse_public_site_origins, parse_url, public_site_origin_for_request, url_with_credentials,
    };
    use crate::UtilsError;
    use percent_encoding::percent_decode_str;
    use url::Url;

    fn decode_userinfo(value: &str) -> String {
        percent_decode_str(value)
            .decode_utf8()
            .unwrap()
            .into_owned()
    }

    #[test]
    fn credentials_are_percent_encoded_once_and_round_trip() {
        let username = "user#[]{}^+=*@:/?%\u{63a7}\u{5236}";
        let password = "pass#[]{}^+=*@:/?%\u{0001}\u{5bc6}\u{7801}";
        let url = url_with_credentials(
            "postgres://db.example:5432/app?sslmode=require#driver",
            Some(username),
            Some(password),
            "database base URL",
        )
        .unwrap();

        assert_eq!(url.host_str(), Some("db.example"));
        assert_eq!(url.path(), "/app");
        assert_eq!(url.query(), Some("sslmode=require"));
        assert_eq!(url.fragment(), Some("driver"));
        assert_eq!(decode_userinfo(url.username()), username);
        assert_eq!(decode_userinfo(url.password().unwrap()), password);
        assert!(!url.as_str().contains(username));
        assert!(!url.as_str().contains(password));
        assert_eq!(Url::parse(url.as_str()).unwrap(), url);
    }

    #[test]
    fn credentials_with_percent_escapes_round_trip_unchanged() {
        // A raw `%2F` must stay the three characters `%`, `2`, `F` after the consumer decodes
        // the userinfo, not become `/`.
        for raw in ["raw%2F#\u{5bc6}\u{7801}", "%41%", "100%25"] {
            let url = url_with_credentials(
                "redis://cache.example:6379/0",
                Some(raw),
                Some(raw),
                "Redis base URL",
            )
            .unwrap();
            assert_eq!(decode_userinfo(url.username()), raw);
            assert_eq!(decode_userinfo(url.password().unwrap()), raw);
        }
    }

    #[test]
    fn credentials_support_password_only_and_empty_username() {
        let password_only = url_with_credentials(
            "redis://cache.example:6379/2?protocol=resp3",
            None,
            Some("#secret[]"),
            "Redis base URL",
        )
        .unwrap();
        assert_eq!(password_only.username(), "");
        assert_eq!(
            decode_userinfo(password_only.password().unwrap()),
            "#secret[]"
        );

        let empty_username = url_with_credentials(
            "redis://cache.example:6379/2",
            Some(""),
            Some("secret"),
            "Redis base URL",
        )
        .unwrap();
        assert_eq!(empty_username.username(), "");
        assert_eq!(empty_username.password(), Some("secret"));
    }

    #[test]
    fn credentials_reject_existing_userinfo_without_exposing_raw_password() {
        for base_url in [
            "redis://user@cache.example/0",
            "redis://:password@cache.example/0",
            "redis://@cache.example/0",
        ] {
            let error = url_with_credentials(
                base_url,
                Some("replacement"),
                Some("raw#replacement"),
                "Redis base URL",
            )
            .unwrap_err();
            assert!(matches!(error, UtilsError::InvalidValue(_)));
            assert!(
                error
                    .to_string()
                    .contains("must not already include userinfo")
            );
            assert!(!error.to_string().contains("raw#replacement"));
        }
    }

    #[test]
    fn credentials_reject_hostless_and_invalid_base_urls() {
        for base_url in [
            "mailto:user@example.com",
            "data:text/plain,hello",
            "redis+unix:///tmp/redis.sock",
        ] {
            let error =
                url_with_credentials(base_url, None, Some("raw#secret"), "credential base URL")
                    .unwrap_err();
            assert!(matches!(error, UtilsError::InvalidValue(_)));
            assert!(
                error
                    .to_string()
                    .contains("must include an authority host for credentials")
            );
            assert!(!error.to_string().contains("raw#secret"));
        }

        let error = url_with_credentials(
            "not a URL",
            Some("user"),
            Some("raw#secret"),
            "credential base URL",
        )
        .unwrap_err();
        assert!(matches!(error, UtilsError::InvalidValue(_)));
        assert!(!error.to_string().contains("raw#secret"));
    }

    #[test]
    fn parse_url_maps_parser_errors_with_context() {
        let parsed = parse_url("https://example.com/callback", "callback URL").unwrap();
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("example.com"));

        let error = parse_url("not a url", "callback URL").unwrap_err();
        assert!(matches!(error, UtilsError::InvalidValue(_)));
        assert!(error.to_string().contains("callback URL:"));
        assert!(error.to_string().contains("relative URL without a base"));
    }

    #[test]
    fn http_base_url_normalization_trims_and_removes_trailing_slashes() {
        assert_eq!(
            normalize_http_base_url(
                " https://example.test/root// ",
                "demo_url",
                HttpBaseUrlOptions::required_without_query_fragment(),
            )
            .unwrap(),
            Some("https://example.test/root".to_string())
        );
    }

    #[test]
    fn http_base_url_normalization_handles_empty_values() {
        assert_eq!(
            normalize_http_base_url(
                "  ",
                "demo_url",
                HttpBaseUrlOptions::optional_without_query_fragment(),
            )
            .unwrap(),
            None
        );
        assert!(
            normalize_http_base_url(
                "  ",
                "demo_url",
                HttpBaseUrlOptions::required_without_query_fragment(),
            )
            .is_err()
        );
    }

    #[test]
    fn http_base_url_normalization_rejects_bad_scheme_and_query_fragment() {
        assert!(
            normalize_http_base_url(
                "ftp://example.test/root",
                "demo_url",
                HttpBaseUrlOptions::required_without_query_fragment(),
            )
            .is_err()
        );
        assert!(
            normalize_http_base_url(
                "https://example.test/root?x=1",
                "demo_url",
                HttpBaseUrlOptions::required_without_query_fragment(),
            )
            .is_err()
        );
        assert!(
            normalize_http_base_url(
                "https://example.test/root#frag",
                "demo_url",
                HttpBaseUrlOptions::required_without_query_fragment(),
            )
            .is_err()
        );
    }

    #[test]
    fn normalize_origin_trims_trailing_slash_and_lowercases() {
        assert_eq!(
            normalize_origin(" HTTPS://Example.COM:8443/ ", false).unwrap(),
            "https://example.com:8443"
        );
    }

    #[test]
    fn normalize_origin_accepts_wildcard_only_when_allowed() {
        assert_eq!(normalize_origin("*", true).unwrap(), "*");
        assert!(normalize_origin("*", false).is_err());
    }

    #[test]
    fn normalize_origin_rejects_invalid_origin_components() {
        assert!(normalize_origin("https://app.example.com/path", false).is_err());
        assert!(normalize_origin("https://app.example.com?x=1", false).is_err());
        assert!(normalize_origin("https://user@app.example.com", false).is_err());
        assert!(normalize_origin("ftp://app.example.com", false).is_err());
        assert!(normalize_origin("https:///missing-host", false).is_err());
    }

    #[test]
    fn normalize_origin_accepts_only_explicit_additional_schemes() {
        use super::normalize_origin_with_additional_schemes;

        let extension_origin = "chrome-extension://iikmkjmpaadaobahmlepeloendndfphd";
        assert!(normalize_origin(extension_origin, false).is_err());
        assert_eq!(
            normalize_origin_with_additional_schemes(
                extension_origin,
                false,
                &["chrome-extension"],
            )
            .unwrap(),
            extension_origin
        );
        assert!(
            normalize_origin_with_additional_schemes(
                "custom-extension://example",
                false,
                &["chrome-extension"],
            )
            .is_err()
        );
    }

    #[test]
    fn public_site_origins_are_normalized_and_deduplicated() {
        assert_eq!(
            normalize_public_site_origins_config_value(
                r#"[" HTTPS://Forge.EXAMPLE.com/ ","https://Panel.example.com","https://forge.example.com"]"#
            )
            .unwrap(),
            r#"["https://forge.example.com","https://panel.example.com"]"#
        );
        assert_eq!(
            parse_public_site_origins(
                r#"["https://forge.example.com","","https://api.example.com"]"#
            )
            .unwrap(),
            vec![
                "https://forge.example.com".to_string(),
                "https://api.example.com".to_string()
            ]
        );
    }

    #[test]
    fn public_site_origins_reject_invalid_entries() {
        assert!(
            normalize_public_site_origins_config_value(r#"["https://forge.example.com/app"]"#)
                .is_err()
        );
        assert!(
            normalize_public_site_origins_config_value(r#"["ftp://forge.example.com"]"#).is_err()
        );
        assert!(normalize_public_site_origins_config_value(r#"["*"]"#).is_err());
        assert!(
            normalize_public_site_origins_config_value(r#""https://forge.example.com""#).is_err()
        );
    }

    #[test]
    fn public_site_origin_for_request_prefers_matching_origin() {
        let origins = vec![
            "https://forge.example.com".to_string(),
            "https://panel.example.com".to_string(),
        ];

        assert_eq!(
            public_site_origin_for_request(&origins, "https", "panel.example.com").as_deref(),
            Some("https://panel.example.com")
        );
        assert_eq!(
            public_site_origin_for_request(&origins, "https", "evil.example.com").as_deref(),
            Some("https://forge.example.com")
        );
    }

    #[test]
    fn url_scheme_predicates_match_http_and_loopback_rules() {
        let https = parse_absolute_url("https://example.com/callback", "callback").unwrap();
        let http_loopback = parse_absolute_url("http://127.0.0.1/callback", "callback").unwrap();
        let http_public = parse_absolute_url("http://example.com/callback", "callback").unwrap();
        let ftp = parse_absolute_url("ftp://example.com/file", "file").unwrap();

        assert!(has_http_scheme(&https));
        assert!(has_http_scheme(&http_loopback));
        assert!(!has_http_scheme(&ftp));
        assert!(is_https_or_loopback_http(&https));
        assert!(is_https_or_loopback_http(&http_loopback));
        assert!(!is_https_or_loopback_http(&http_public));
    }
}
