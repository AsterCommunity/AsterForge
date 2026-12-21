#![expect(
    clippy::map_err_ignore,
    reason = "metadata parsing deliberately collapses library errors to fixed protocol causes"
)]

//! `OpenID` Connect Discovery retrieval and strict metadata validation.

use super::{IssuerPolicy, OidcError};
use aster_forge_crypto::SignatureAlgorithm;
use aster_forge_http::{HttpClient, ResponseBodyError, read_reqwest_body_limited};
use aster_forge_utils::net::is_loopback_host;
use url::Url;

const DISCOVERY_MAX_BYTES: usize = 1024 * 1024;

/// Validated `OpenID` Provider metadata used by one client.
#[derive(Clone)]
pub struct ProviderMetadata {
    configured_issuer: String,
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: Option<String>,
    jwks_uri: String,
    signing_algorithms: Vec<SignatureAlgorithm>,
}

impl ProviderMetadata {
    pub(crate) fn is_bound_to(&self, configured_issuer: &str) -> bool {
        self.configured_issuer == configured_issuer
    }

    /// The exact issuer advertised by the provider.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// The validated authorization endpoint.
    #[must_use]
    pub fn authorization_endpoint(&self) -> &str {
        &self.authorization_endpoint
    }

    /// The validated token endpoint.
    #[must_use]
    pub fn token_endpoint(&self) -> &str {
        &self.token_endpoint
    }

    /// The optional validated `UserInfo` endpoint.
    #[must_use]
    pub fn userinfo_endpoint(&self) -> Option<&str> {
        self.userinfo_endpoint.as_deref()
    }

    /// The validated JWKS endpoint.
    #[must_use]
    pub fn jwks_uri(&self) -> &str {
        &self.jwks_uri
    }

    /// Whether discovery permits `algorithm` for an ID token.
    #[must_use]
    pub fn allows_algorithm(&self, algorithm: SignatureAlgorithm) -> bool {
        self.signing_algorithms.contains(&algorithm)
    }
}

pub(crate) async fn discover(
    configured_issuer: &str,
    policy: &dyn IssuerPolicy,
    http: &HttpClient,
) -> Result<ProviderMetadata, OidcError> {
    let discovery_url = discovery_url(configured_issuer)?;
    let response = http
        .get(discovery_url)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|_| OidcError::MetadataRequest)?;
    if !response.status().is_success() {
        return Err(OidcError::MetadataStatus(response.status().as_u16()));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok());
    if !has_json_content_type(content_type) {
        return Err(OidcError::InvalidMetadata);
    }
    let body = read_reqwest_body_limited(response, DISCOVERY_MAX_BYTES)
        .await
        .map_err(|error| match error {
            ResponseBodyError::TooLarge { .. } => OidcError::MetadataTooLarge,
            ResponseBodyError::Read(_) => OidcError::MetadataRequest,
        })?;
    parse_metadata(&body, configured_issuer, policy)
}

pub(crate) fn validate_issuer_url(value: &str) -> Result<(), OidcError> {
    let parsed = Url::parse(value).map_err(|_| OidcError::InvalidMetadata)?;
    validate_transport_url(&parsed, UrlRole::Issuer, LocalEndpoints::Allowed)
}

fn discovery_url(configured_issuer: &str) -> Result<String, OidcError> {
    validate_issuer_url(configured_issuer)?;
    Ok(format!(
        "{}/.well-known/openid-configuration",
        configured_issuer.trim_end_matches('/')
    ))
}

fn parse_metadata(
    body: &[u8],
    configured_issuer: &str,
    policy: &dyn IssuerPolicy,
) -> Result<ProviderMetadata, OidcError> {
    let value = crate::json::parse(body, 16).ok_or(OidcError::InvalidMetadata)?;
    let object = value.as_object().ok_or(OidcError::InvalidMetadata)?;
    let configured = Url::parse(configured_issuer).map_err(|_| OidcError::InvalidMetadata)?;
    let local_endpoints = if configured.host_str().is_some_and(is_local_host) {
        LocalEndpoints::Allowed
    } else {
        LocalEndpoints::Forbidden
    };

    let issuer = required_string(object, "issuer")?;
    validate_issuer_url(issuer)?;
    if !policy.accepts_discovery(configured_issuer, issuer) {
        return Err(OidcError::DiscoveryIssuerMismatch);
    }
    let authorization_endpoint =
        validated_endpoint(object, "authorization_endpoint", local_endpoints)?;
    let token_endpoint = validated_endpoint(object, "token_endpoint", local_endpoints)?;
    let jwks_uri = validated_endpoint(object, "jwks_uri", local_endpoints)?;
    let userinfo_endpoint = match object.get("userinfo_endpoint") {
        None => None,
        Some(_) => Some(validated_endpoint(
            object,
            "userinfo_endpoint",
            local_endpoints,
        )?),
    };

    let algorithms = object
        .get("id_token_signing_alg_values_supported")
        .and_then(serde_json::Value::as_array)
        .ok_or(OidcError::InvalidMetadata)?;
    if algorithms.is_empty() || algorithms.len() > 32 {
        return Err(OidcError::InvalidMetadata);
    }
    let mut signing_algorithms = Vec::new();
    for algorithm in algorithms {
        let algorithm = algorithm.as_str().ok_or(OidcError::InvalidMetadata)?;
        if let Ok(algorithm) = SignatureAlgorithm::from_jose_name(algorithm)
            && !signing_algorithms.contains(&algorithm)
        {
            signing_algorithms.push(algorithm);
        }
    }
    if signing_algorithms.is_empty() {
        return Err(OidcError::InvalidMetadata);
    }

    Ok(ProviderMetadata {
        configured_issuer: configured_issuer.to_owned(),
        issuer: issuer.to_owned(),
        authorization_endpoint,
        token_endpoint,
        userinfo_endpoint,
        jwks_uri,
        signing_algorithms,
    })
}

#[cfg(feature = "testing")]
pub(crate) fn fuzz_parse(body: &[u8]) -> bool {
    let Some(value) = crate::json::parse(body, 16) else {
        return false;
    };
    let Some(issuer) = value
        .as_object()
        .and_then(|object| object.get("issuer"))
        .and_then(serde_json::Value::as_str)
    else {
        return false;
    };
    parse_metadata(body, issuer, &super::ExactIssuer).is_ok()
}

fn required_string<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    field: &'static str,
) -> Result<&'a str, OidcError> {
    object
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 4096)
        .ok_or(OidcError::InvalidMetadata)
}

fn validated_endpoint(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &'static str,
    local_endpoints: LocalEndpoints,
) -> Result<String, OidcError> {
    let value = required_string(object, field)?;
    let parsed = Url::parse(value).map_err(|_| OidcError::InvalidMetadata)?;
    validate_transport_url(&parsed, UrlRole::Endpoint, local_endpoints)?;
    Ok(value.to_owned())
}

fn validate_transport_url(
    parsed: &Url,
    role: UrlRole,
    local_endpoints: LocalEndpoints,
) -> Result<(), OidcError> {
    let host = parsed.host_str().ok_or(OidcError::InvalidMetadata)?;
    let local_host = is_local_host(host);
    let allow_local = local_endpoints == LocalEndpoints::Allowed;
    let loopback_http = parsed.scheme() == "http" && allow_local && is_loopback_host(host);
    if parsed.scheme() != "https" && !loopback_http {
        return Err(OidcError::InvalidMetadata);
    }
    if (role == UrlRole::Endpoint && local_host && !allow_local)
        || (parsed.scheme() == "http" && !loopback_http)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || (role == UrlRole::Issuer && parsed.query().is_some())
    {
        return Err(OidcError::InvalidMetadata);
    }
    Ok(())
}

fn is_local_host(host: &str) -> bool {
    if is_loopback_host(host)
        || host
            .to_ascii_lowercase()
            .strip_suffix(".localhost")
            .is_some()
    {
        return true;
    }
    let host = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(address)) => is_non_public_ipv4(address),
        Ok(std::net::IpAddr::V6(address)) => {
            address.to_ipv4_mapped().is_some_and(is_non_public_ipv4)
                || address.is_unique_local()
                || address.is_unicast_link_local()
                || address.is_unspecified()
        }
        Err(_) => false,
    }
}

fn is_non_public_ipv4(address: std::net::Ipv4Addr) -> bool {
    let [first, second, _, _] = address.octets();
    address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_unspecified()
        || first == 100 && (64..=127).contains(&second)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UrlRole {
    Issuer,
    Endpoint,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalEndpoints {
    Allowed,
    Forbidden,
}

fn has_json_content_type(value: Option<&str>) -> bool {
    value
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case("application/json"))
}

#[cfg(test)]
mod tests {
    #![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

    use super::*;

    fn valid() -> serde_json::Value {
        serde_json::json!({
            "issuer": "https://issuer.example/path",
            "authorization_endpoint": "https://issuer.example/authorize",
            "token_endpoint": "https://issuer.example/token",
            "userinfo_endpoint": "https://issuer.example/userinfo",
            "jwks_uri": "https://issuer.example/jwks",
            "id_token_signing_alg_values_supported": ["RS256", "ES384"]
        })
    }

    fn rejects(value: &serde_json::Value) -> OidcError {
        match parse_metadata(
            value.to_string().as_bytes(),
            "https://issuer.example/path",
            &super::super::ExactIssuer,
        ) {
            Err(error) => error,
            Ok(_) => panic!("metadata was accepted: {value}"),
        }
    }

    #[test]
    fn discovery_requires_exact_issuer_and_https_without_fragments_or_queries() {
        let mut wrong = valid();
        wrong["issuer"] = serde_json::json!("https://issuer.example/path/");
        assert_eq!(rejects(&wrong), OidcError::DiscoveryIssuerMismatch);
        for field in [
            "authorization_endpoint",
            "token_endpoint",
            "jwks_uri",
            "userinfo_endpoint",
        ] {
            let mut plain_http = valid();
            plain_http[field] = serde_json::json!("http://issuer.example/endpoint");
            assert_eq!(rejects(&plain_http), OidcError::InvalidMetadata, "{field}");
            let mut fragment = valid();
            fragment[field] = serde_json::json!("https://issuer.example/endpoint#fragment");
            assert_eq!(rejects(&fragment), OidcError::InvalidMetadata, "{field}");
        }
        let mut query = valid();
        query["issuer"] = serde_json::json!("https://issuer.example/path?tenant=one");
        assert_eq!(rejects(&query), OidcError::InvalidMetadata);
    }

    #[test]
    fn discovery_rejects_missing_fields_bad_types_duplicates_and_empty_allow_list() {
        for field in [
            "issuer",
            "authorization_endpoint",
            "token_endpoint",
            "jwks_uri",
        ] {
            let mut missing = valid();
            missing.as_object_mut().unwrap().remove(field);
            assert_eq!(rejects(&missing), OidcError::InvalidMetadata, "{field}");
        }
        let mut no_supported = valid();
        no_supported["id_token_signing_alg_values_supported"] =
            serde_json::json!(["HS256", "RS512"]);
        assert_eq!(rejects(&no_supported), OidcError::InvalidMetadata);
        let mut non_string = valid();
        non_string["id_token_signing_alg_values_supported"] = serde_json::json!([256]);
        assert_eq!(rejects(&non_string), OidcError::InvalidMetadata);
        let duplicate =
            br#"{"issuer":"https://issuer.example/path","issuer":"https://issuer.example/path"}"#;
        assert_eq!(
            parse_metadata(
                duplicate,
                "https://issuer.example/path",
                &super::super::ExactIssuer
            )
            .err()
            .unwrap(),
            OidcError::InvalidMetadata
        );
    }

    #[test]
    fn local_endpoints_require_a_local_configured_issuer() {
        for endpoint in [
            "http://127.0.0.1:8080/token",
            "https://127.0.0.1:8443/token",
            "https://10.0.0.8/token",
            "https://[::1]/token",
            "https://[::ffff:127.0.0.1]/token",
            "https://100.64.0.1/token",
        ] {
            let host = Url::parse(endpoint).unwrap();
            assert!(
                is_local_host(host.host_str().unwrap()),
                "{endpoint}: {:?}",
                host.host_str()
            );
            let mut value = valid();
            value["token_endpoint"] = serde_json::json!(endpoint);
            assert_eq!(rejects(&value), OidcError::InvalidMetadata, "{endpoint}");
        }

        let local_issuer = "http://127.0.0.1:8080/tenant";
        let local = serde_json::json!({
            "issuer": local_issuer,
            "authorization_endpoint": "http://127.0.0.1:8080/authorize",
            "token_endpoint": "http://127.0.0.1:8080/token",
            "jwks_uri": "http://127.0.0.1:8080/jwks",
            "id_token_signing_alg_values_supported": ["RS256"]
        });
        parse_metadata(
            local.to_string().as_bytes(),
            local_issuer,
            &super::super::ExactIssuer,
        )
        .unwrap();
    }
}
