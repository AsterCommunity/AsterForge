//! Product-neutral normalization helpers for external authentication settings.
//!
//! These helpers cover small validation rules that recur in Aster services: provider keys, scopes,
//! claim names, provider URLs, allow-listed email domains, flow tokens and return paths. Login-flow
//! secrets are hashed with `aster_forge_crypto::TokenHash`. Product crates still own callback URL construction, local email validation,
//! persisted provider rows, API error codes, and account-linking policy.

use crate::{
    ExternalAuthError, ExternalAuthFieldProblem as Problem, Result, provider::ExternalAuthProtocol,
};

/// Default scopes used when a provider or request does not specify its own scope list.
pub const DEFAULT_SCOPES: &str = "openid email profile";

/// Default maximum length for external-auth provider URLs.
pub const DEFAULT_EXTERNAL_AUTH_URL_MAX_LEN: usize = 2048;

/// Default maximum length for provider identity namespace values such as issuer URLs.
pub const DEFAULT_EXTERNAL_AUTH_IDENTITY_NAMESPACE_MAX_LEN: usize = 512;

/// Normalizes an application-owned provider key.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_provider_key(value: &str) -> Result<String> {
    let key = value.trim().to_ascii_lowercase();
    if key.len() < 2 || key.len() > 64 {
        return Err(ExternalAuthError::invalid(
            "key",
            Problem::LengthOutOfRange {
                min_bytes: 2,
                max_bytes: 64,
            },
        ));
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(ExternalAuthError::invalid("key", Problem::NotKeyCharacters));
    }
    if key.starts_with('-') || key.ends_with('-') {
        return Err(ExternalAuthError::invalid("key", Problem::EdgeHyphen));
    }
    Ok(key)
}

/// Normalizes a required string field with a byte-length limit.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_required_field(
    value: &str,
    field: &'static str,
    max_len: usize,
) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ExternalAuthError::invalid(field, Problem::Empty));
    }
    if trimmed.len() > max_len {
        return Err(ExternalAuthError::invalid(
            field,
            Problem::TooLong { max_bytes: max_len },
        ));
    }
    Ok(trimmed.to_string())
}

/// Normalizes an optional provider claim name.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_optional_claim(
    value: Option<String>,
    field: &'static str,
) -> Result<Option<String>> {
    match value {
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else if trimmed.len() > 128 {
                Err(ExternalAuthError::invalid(
                    field,
                    Problem::TooLong { max_bytes: 128 },
                ))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        None => Ok(None),
    }
}

/// Normalizes scopes with a caller-provided default.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_scopes_with_default(
    value: Option<&str>,
    default_scopes: &str,
    protocol: ExternalAuthProtocol,
) -> Result<String> {
    let raw = value.unwrap_or(default_scopes);
    let mut scopes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for scope in raw.split_whitespace() {
        let scope = scope.trim();
        if scope.is_empty() || !seen.insert(scope) {
            continue;
        }
        if scope.chars().any(char::is_control) {
            return Err(ExternalAuthError::invalid(
                "scopes",
                Problem::ContainsControl,
            ));
        }
        if scope.len() > 128 {
            return Err(ExternalAuthError::invalid(
                "scopes",
                Problem::TooLong { max_bytes: 128 },
            ));
        }
        scopes.push(scope.to_string());
    }
    if protocol == ExternalAuthProtocol::Oidc && !scopes.iter().any(|scope| scope == "openid") {
        scopes.insert(0, "openid".to_string());
    }
    Ok(scopes.join(" "))
}

/// Normalizes scopes with Forge's default `openid email profile` value.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_scopes(value: Option<&str>, protocol: ExternalAuthProtocol) -> Result<String> {
    normalize_scopes_with_default(value, DEFAULT_SCOPES, protocol)
}

fn parse_external_auth_url(value: &str, field: &'static str) -> Result<url::Url> {
    url::Url::parse(value)
        .map_err(|error| ExternalAuthError::invalid(field, Problem::NotUrl(error.into())))
}

fn normalize_optional_url(
    value: Option<String>,
    field: &'static str,
    max_len: usize,
) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_len {
        return Err(ExternalAuthError::invalid(
            field,
            Problem::TooLong { max_bytes: max_len },
        ));
    }
    let parsed = parse_external_auth_url(trimmed, field)?;
    // `http` is the operator's choice (a self-hosted provider on a LAN), never refused.
    //
    // Trust boundary: the generic OIDC and OAuth2 drivers trust the operator-configured issuer,
    // discovery document and endpoint URLs, and apply no private-network policy of their own.
    // Keeping provider endpoints out of internal networks is a deployment and product
    // responsibility; a product that needs to pin addresses injects a trusted transport
    // (`provider::ExternalAuthProviderConfig::outbound_http_client`, built with
    // `aster_forge_http`'s `resolve_to_addrs` and `no_proxy`). Those tools have narrow reach:
    // `resolve_to_addrs` pins only the hostnames it lists, and `no_proxy` only disables
    // proxies. The authorization, token, userinfo and JWKS endpoints the discovery document
    // returns are hosts of their own, and the driver does not check them against the issuer.
    // Isolating internal networks therefore needs the product's egress policy or target
    // allowlist to cover every host discovery may return; pinning the issuer host alone is
    // necessary but not sufficient.
    if !aster_forge_utils::url::has_http_scheme(&parsed) {
        return Err(ExternalAuthError::invalid(field, Problem::NotHttpScheme));
    }
    if parsed.fragment().is_some() {
        return Err(ExternalAuthError::invalid(field, Problem::HasFragment));
    }
    Ok(Some(trimmed.to_string()))
}

/// Normalizes an icon URL that may be a root-relative path or an `http` or `https` URL.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_icon_url_input(value: Option<String>, max_len: usize) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_len {
        return Err(ExternalAuthError::invalid(
            "icon_url",
            Problem::TooLong { max_bytes: max_len },
        ));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(ExternalAuthError::invalid(
            "icon_url",
            Problem::ContainsWhitespace,
        ));
    }
    if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        return Ok(Some(trimmed.to_string()));
    }
    let parsed = parse_external_auth_url(trimmed, "icon_url")?;
    if !aster_forge_utils::url::has_http_scheme(&parsed) {
        return Err(ExternalAuthError::invalid(
            "icon_url",
            Problem::NotPathOrHttpUrl,
        ));
    }
    if parsed.fragment().is_some() {
        return Err(ExternalAuthError::invalid("icon_url", Problem::HasFragment));
    }
    Ok(Some(trimmed.to_string()))
}

/// Whether a provider kind takes an endpoint or issuer field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointRequirement {
    /// The field must be set.
    Required,
    /// The field may be set.
    Optional,
    /// The provider kind has no such field: a value is refused.
    Unsupported,
}

/// Normalizes an issuer URL.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_issuer_url_input(
    value: Option<String>,
    requirement: EndpointRequirement,
    max_len: usize,
) -> Result<Option<String>> {
    let Some(issuer) = normalize_optional_url(value, "issuer_url", max_len)? else {
        if requirement == EndpointRequirement::Required {
            return Err(ExternalAuthError::invalid("issuer_url", Problem::Empty));
        }
        return Ok(None);
    };
    if requirement == EndpointRequirement::Unsupported {
        return Err(ExternalAuthError::invalid(
            "issuer_url",
            Problem::NotSupported,
        ));
    }
    let parsed = parse_external_auth_url(&issuer, "issuer_url")?;
    if parsed.query().is_some() {
        return Err(ExternalAuthError::invalid("issuer_url", Problem::HasQuery));
    }
    Ok(Some(issuer.trim_end_matches('/').to_string()))
}

/// Normalizes a manually configured provider endpoint.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_manual_endpoint_input(
    value: Option<String>,
    field: &'static str,
    requirement: EndpointRequirement,
    max_len: usize,
) -> Result<Option<String>> {
    let endpoint = normalize_optional_url(value, field, max_len)?;
    match (&endpoint, requirement) {
        (Some(_), EndpointRequirement::Unsupported) => {
            Err(ExternalAuthError::invalid(field, Problem::NotSupported))
        }
        (None, EndpointRequirement::Required) => {
            Err(ExternalAuthError::invalid(field, Problem::Empty))
        }
        (Some(_), EndpointRequirement::Required | EndpointRequirement::Optional)
        | (None, EndpointRequirement::Optional | EndpointRequirement::Unsupported) => Ok(endpoint),
    }
}

/// Normalizes an allow-list of email domains into a stable JSON string.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_allowed_domains(value: Option<Vec<String>>) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let mut domains = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in value {
        let domain = raw.trim().trim_start_matches('@').to_ascii_lowercase();
        if domain.is_empty() {
            continue;
        }
        if domain.len() > 253
            || !domain.contains('.')
            || domain
                .chars()
                .any(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'))
        {
            return Err(ExternalAuthError::invalid(
                "allowed_domains",
                Problem::NotDomain,
            ));
        }
        if seen.insert(domain.clone()) {
            domains.push(domain);
        }
    }
    if domains.is_empty() {
        return Ok(None);
    }
    // A `Value` renders without a fallible serializer.
    Ok(Some(serde_json::Value::from(domains).to_string()))
}

/// Parses a stored allow-list JSON string into domain entries.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn parse_allowed_domains(raw: Option<&str>) -> Result<Vec<String>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<String>>(trimmed)
        .map_err(|error| ExternalAuthError::stored("allowed_domains", Problem::json(&error)))
}

/// Returns whether an email address is allowed by a stored allow-list JSON string.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn email_domain_allowed(allowed_domains: Option<&str>, email: &str) -> Result<bool> {
    let domains = parse_allowed_domains(allowed_domains)?;
    if domains.is_empty() {
        return Ok(true);
    }
    let Some((_, domain)) = email.rsplit_once('@') else {
        return Ok(false);
    };
    let domain = domain.to_ascii_lowercase();
    Ok(domains.iter().any(|allowed| allowed == &domain))
}

/// Normalizes a post-login return path.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_return_path(value: Option<&str>, max_len: usize) -> Result<String> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok("/".to_string());
    };
    if !value.starts_with('/')
        || value.starts_with("//")
        || value.contains('\\')
        || value.chars().any(char::is_control)
    {
        return Err(ExternalAuthError::invalid(
            "return_path",
            Problem::NotRootRelativePath,
        ));
    }
    if value.len() > max_len {
        return Err(ExternalAuthError::invalid(
            "return_path",
            Problem::TooLong { max_bytes: max_len },
        ));
    }
    Ok(value.to_string())
}

/// Normalizes an external-auth flow token supplied by a client.
///
/// # Errors
///
/// Returns [`ExternalAuthError`] when the provider input violates its format, length, or protocol contract.
pub fn normalize_flow_token(value: &str, max_len: usize) -> Result<String> {
    let token = value.trim();
    if token.is_empty() {
        return Err(ExternalAuthError::invalid("flow_token", Problem::Empty));
    }
    if token.len() > max_len {
        return Err(ExternalAuthError::invalid(
            "flow_token",
            Problem::TooLong { max_bytes: max_len },
        ));
    }
    if token.chars().any(char::is_whitespace) {
        return Err(ExternalAuthError::invalid(
            "flow_token",
            Problem::ContainsWhitespace,
        ));
    }
    Ok(token.to_string())
}

#[cfg(test)]
mod tests;
