//! Generic `OAuth2` authorization-code provider driver.
//!
//! This driver supports manually configured authorization, token, and userinfo endpoints. It owns
//! the shared `OAuth2` mechanics reused by fixed-endpoint providers: PKCE generation, token exchange,
//! userinfo retrieval, safe endpoint diagnostics, and JSON claim extraction with dotted-path and
//! JSON-pointer support.

use crate::flow::EmailVerification;
use aster_forge_utils::text::FreeText;
use async_trait::async_trait;
use base64::Engine as _;
use rand::RngExt;
use reqwest::header;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::provider::{ExternalAuthProtocol, ExternalAuthProviderKind};
use crate::{
    ExternalAuthError, ExternalAuthFieldProblem, ProviderFailure, ProviderProblem, ProviderStep,
    Result,
};
use crate::{
    flow::{ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile},
    provider::{
        ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
        ExternalAuthProviderTestCheck, ExternalAuthProviderTestResult,
    },
};

use super::endpoint::{Replies, ReplyRules, read_body, request_failed, rfc_problem};

const OAUTH2_DEFAULT_SCOPES: &str = "openid email profile";
const OAUTH2_NAMESPACE_MAX_LEN: usize = 512;
const OAUTH2_SUBJECT_MAX_LEN: usize = 255;
const OAUTH2_SNAPSHOT_MAX_LEN: usize = 255;
const TOKEN_ENDPOINT_TIMEOUT_SECS: u64 = 15;

#[derive(Clone, Copy)]
enum OAuth2TokenAuthMethod {
    ClientSecretPost,
    PublicClient,
}

#[derive(Clone, Copy)]
struct OAuth2TokenRequest<'a> {
    token_url: &'a str,
    provider: &'a ExternalAuthProviderConfig,
    code: &'a str,
    redirect_uri: &'a str,
    pkce_verifier: &'a str,
    auth_method: OAuth2TokenAuthMethod,
    client_secret: Option<&'a str>,
}

impl OAuth2TokenRequest<'_> {
    fn with_auth_method(self, auth_method: OAuth2TokenAuthMethod) -> Self {
        Self {
            auth_method,
            ..self
        }
    }
}

/// Generic `OAuth2` provider driver with manually configured endpoints.
#[derive(Default)]
pub struct OAuth2ProviderDriver;

/// No `Debug`: it holds the access token.
#[derive(Deserialize)]
struct OAuth2TokenResponse {
    access_token: String,
    #[serde(default)]
    token_type: Option<String>,
}

impl OAuth2ProviderDriver {
    /// Creates a generic `OAuth2` provider driver.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ExternalAuthProviderDriver for OAuth2ProviderDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        ExternalAuthProviderKind::GenericOAuth2
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        ExternalAuthProviderDescriptor {
            kind: ExternalAuthProviderKind::GenericOAuth2,
            protocol: ExternalAuthProtocol::OAuth2,
            display_name: "Generic OAuth2",
            description: "OAuth2 authorization-code sign-in using manually configured authorization, token and userinfo endpoints.",
            default_scopes: OAUTH2_DEFAULT_SCOPES,
            issuer_url_required: false,
            manual_endpoint_configuration_supported: true,
            authorization_url_required: true,
            token_url_required: true,
            userinfo_url_required: true,
            supports_discovery: false,
            supports_pkce: true,
            supports_email_verified_claim: true,
        }
    }

    async fn start_authorization(
        &self,
        provider: &ExternalAuthProviderConfig,
        redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        let authorization_url =
            require_url(provider.authorization_url.as_deref(), "authorization_url")?;
        let mut authorization_url = validate_url(authorization_url, "authorization_url")?;
        let state = format!("oauth2_{}", aster_forge_utils::id::new_short_token());
        let pkce_verifier = build_pkce_verifier();
        let pkce_challenge = build_pkce_challenge(&pkce_verifier);

        {
            let mut query = authorization_url.query_pairs_mut();
            query.append_pair("response_type", "code");
            query.append_pair("client_id", &provider.client_id);
            query.append_pair("redirect_uri", redirect_uri);
            query.append_pair("scope", provider.scopes.trim());
            query.append_pair("state", &state);
            query.append_pair("code_challenge", &pkce_challenge);
            query.append_pair("code_challenge_method", "S256");
        }

        Ok(ExternalAuthAuthorizationStart {
            authorization_url: authorization_url.to_string(),
            state,
            nonce: None,
            pkce_verifier: Some(pkce_verifier),
        })
    }

    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        let pkce_verifier = callback.pkce_verifier.ok_or(ExternalAuthError::stored(
            "pkce_verifier",
            ExternalAuthFieldProblem::Missing,
        ))?;
        let http_client = oauth2_http_client(provider)?;
        let token = exchange_code_for_token(
            &http_client,
            provider,
            &callback.code,
            &callback.redirect_uri,
            &pkce_verifier,
            rfc_problem,
        )
        .await?;
        let profile_json = fetch_userinfo(&http_client, provider, &token, rfc_problem).await?;
        profile_from_userinfo(provider, &profile_json)
    }

    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        let authorization_url =
            require_url(provider.authorization_url.as_deref(), "authorization_url")?;
        let token_url = require_url(provider.token_url.as_deref(), "token_url")?;
        let userinfo_url = require_url(provider.userinfo_url.as_deref(), "userinfo_url")?;
        validate_url(authorization_url, "authorization_url")?;
        validate_url(token_url, "token_url")?;
        validate_url(userinfo_url, "userinfo_url")?;
        require_client_id(provider)?;

        Ok(ExternalAuthProviderTestResult {
            provider: self.descriptor().display_name.to_string(),
            issuer: provider.issuer_url.clone(),
            authorization_endpoint: Some(authorization_url.to_string()),
            token_endpoint: Some(token_url.to_string()),
            userinfo_endpoint: Some(userinfo_url.to_string()),
            jwks_key_count: None,
            checks: vec![
                ExternalAuthProviderTestCheck {
                    name: "manual_endpoints".to_string(),
                    success: true,
                    message: "OAuth2 authorization, token and userinfo endpoints are configured"
                        .to_string(),
                },
                ExternalAuthProviderTestCheck {
                    name: "authorization_code".to_string(),
                    success: true,
                    message:
                        "OAuth2 client credentials require a real authorization code to validate"
                            .to_string(),
                },
            ],
        })
    }
}

/// Builds the outbound HTTP client shared by Generic `OAuth2` and specialized
/// OAuth2-backed providers such as GitHub.
///
/// GitHub rejects API calls without a User-Agent header, so keep the project
/// user agent on the shared client instead of setting it per request.
pub(super) fn oauth2_http_client(
    provider: &ExternalAuthProviderConfig,
) -> Result<aster_forge_http::HttpClient> {
    if let Some(client) = &provider.outbound_http_client {
        return Ok(client.clone());
    }
    crate::default_outbound_http_client(
        provider,
        std::time::Duration::from_secs(TOKEN_ENDPOINT_TIMEOUT_SECS),
    )
}

/// The configured endpoint `field`, refused when absent or blank.
pub(super) fn require_url<'a>(value: Option<&'a str>, field: &'static str) -> Result<&'a str> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(ExternalAuthError::invalid(
            field,
            ExternalAuthFieldProblem::Empty,
        ))
}

/// Parses the configured endpoint `field`: an absolute `http` or `https` URL.
///
/// Private and loopback hosts are deliberately allowed: the endpoint is operator configuration,
/// and a private deployment may run its identity provider inside its network. The default HTTP
/// client never follows redirects and applies the shared timeout; an injected client's redirect
/// and timeout policy is the product's. Responses stay bounded either way; isolation is the
/// deployment's egress policy.
pub(super) fn validate_url(value: &str, field: &'static str) -> Result<Url> {
    let parsed = Url::parse(value).map_err(|error| {
        ExternalAuthError::invalid(field, ExternalAuthFieldProblem::NotUrl(error.into()))
    })?;
    if !aster_forge_utils::url::has_http_scheme(&parsed) {
        return Err(ExternalAuthError::invalid(
            field,
            ExternalAuthFieldProblem::NotHttpScheme,
        ));
    }
    Ok(parsed)
}

/// Refuses a provider without a client ID.
pub(super) fn require_client_id(provider: &ExternalAuthProviderConfig) -> Result<()> {
    if provider.client_id.trim().is_empty() {
        return Err(ExternalAuthError::invalid(
            "client_id",
            ExternalAuthFieldProblem::Empty,
        ));
    }
    Ok(())
}

/// Decodes a reply body; one that is not the expected document is an invalid response.
fn decode_json<T: serde::de::DeserializeOwned>(body: &[u8], step: ProviderStep) -> Result<T> {
    serde_json::from_slice(body).map_err(|error| {
        ProviderFailure::new(step, ProviderProblem::InvalidResponse)
            .with_raw(error)
            .into()
    })
}

/// The JSON document of a userinfo-style response, or the failure it reports.
pub(super) async fn read_json<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    step: ProviderStep,
    replies: Replies<'_>,
) -> Result<T> {
    if !response.status().is_success() {
        return Err(replies.error_status(response, step).await.into());
    }
    decode_json(&read_body(response, step).await?, step)
}

fn build_pkce_verifier() -> String {
    let mut bytes = [0_u8; 32];
    let mut rng = rand::rng();
    rng.fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn build_pkce_challenge(verifier: &str) -> String {
    let mut hasher = aster_forge_crypto::Sha256Hasher::new();
    hasher.update(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hasher.finalize())
}

pub(super) async fn exchange_code_for_token(
    http_client: &aster_forge_http::HttpClient,
    provider: &ExternalAuthProviderConfig,
    code: &str,
    redirect_uri: &str,
    pkce_verifier: &str,
    rules: ReplyRules,
) -> Result<String> {
    let result = async {
        let token_url = require_url(provider.token_url.as_deref(), "token_url")?;
        validate_url(token_url, "token_url")?;

        let client_secret = provider
            .client_secret
            .as_deref()
            .map(str::trim)
            .filter(|secret| !secret.is_empty());
        let token_request = OAuth2TokenRequest {
            token_url,
            provider,
            code,
            redirect_uri,
            pkce_verifier,
            auth_method: OAuth2TokenAuthMethod::PublicClient,
            client_secret,
        };
        let response = if client_secret.is_some() {
            send_token_request(
                http_client,
                token_request.with_auth_method(OAuth2TokenAuthMethod::ClientSecretPost),
            )
            .await?
        } else {
            send_token_request(http_client, token_request).await?
        };
        let body = Replies::new(provider, rules).token_reply(response).await?;
        let token_response: OAuth2TokenResponse = decode_json(&body, ProviderStep::TokenExchange)?;
        if token_response.access_token.trim().is_empty() {
            return Err(ExternalAuthError::provider(
                ProviderStep::TokenExchange,
                ProviderProblem::MissingField {
                    field: "access_token",
                },
            ));
        }
        if let Some(token_type) = token_response.token_type.as_deref()
            && !token_type.eq_ignore_ascii_case("bearer")
        {
            return Err(ExternalAuthError::provider(
                ProviderStep::TokenExchange,
                ProviderProblem::UnsupportedTokenType,
            ));
        }
        Ok(token_response.access_token)
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::TokenExchange, result)
}

async fn send_token_request(
    http_client: &aster_forge_http::HttpClient,
    token_request: OAuth2TokenRequest<'_>,
) -> Result<reqwest::Response> {
    let form = {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        serializer.append_pair("grant_type", "authorization_code");
        serializer.append_pair("code", token_request.code);
        serializer.append_pair("redirect_uri", token_request.redirect_uri);
        serializer.append_pair("code_verifier", token_request.pkce_verifier);
        match token_request.auth_method {
            OAuth2TokenAuthMethod::ClientSecretPost => {
                serializer.append_pair("client_id", &token_request.provider.client_id);
                if let Some(secret) = token_request.client_secret {
                    serializer.append_pair("client_secret", secret);
                }
            }
            OAuth2TokenAuthMethod::PublicClient => {
                serializer.append_pair("client_id", &token_request.provider.client_id);
            }
        }
        serializer.finish()
    };

    let request = http_client
        .post(token_request.token_url)
        .header(header::ACCEPT, "application/json")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form);

    request
        .send()
        .await
        .map_err(|error| request_failed(ProviderStep::TokenExchange, error).into())
}

pub(super) async fn fetch_userinfo(
    http_client: &aster_forge_http::HttpClient,
    provider: &ExternalAuthProviderConfig,
    access_token: &str,
    rules: ReplyRules,
) -> Result<Value> {
    let result = async {
        let userinfo_url = require_url(provider.userinfo_url.as_deref(), "userinfo_url")?;
        validate_url(userinfo_url, "userinfo_url")?;
        let response = http_client
            .get(userinfo_url)
            .bearer_auth(access_token)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| request_failed(ProviderStep::Userinfo, error))?;
        read_json(
            response,
            ProviderStep::Userinfo,
            Replies::new(provider, rules),
        )
        .await
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::Userinfo, result)
}

pub(super) fn profile_from_userinfo(
    provider: &ExternalAuthProviderConfig,
    userinfo: &Value,
) -> Result<ExternalAuthProfile> {
    let subject_claim = provider.subject_claim.as_deref().unwrap_or("sub");
    let subject = extract_claim_string(userinfo, subject_claim)
        .or_else(|| {
            if subject_claim == "sub" {
                extract_claim_string(userinfo, "id")
            } else {
                None
            }
        })
        .ok_or_else(|| invalid_claim("subject"))?;
    let subject = validate_required_claim(&subject, "subject", OAUTH2_SUBJECT_MAX_LEN)?;

    let email = extract_claim_string(userinfo, provider.email_claim.as_deref().unwrap_or("email"))
        .map(|email| email.trim().to_string())
        .filter(|email| !email.is_empty());
    if let Some(email) = email.as_deref() {
        #[expect(
            clippy::map_err_ignore,
            reason = "the email's validation error holds the claim's value, which never reaches an \
                      error (R1)"
        )]
        aster_forge_validation::email::validate_email(email).map_err(|_| invalid_claim("email"))?;
    }

    Ok(ExternalAuthProfile {
        identity_namespace: identity_namespace(provider)?,
        subject,
        email,
        email_verification: if extract_claim_bool(
            userinfo,
            provider
                .email_verified_claim
                .as_deref()
                .unwrap_or("email_verified"),
        ) == Some(true)
        {
            EmailVerification::Verified
        } else {
            EmailVerification::Unverified
        },
        display_name: normalize_optional_snapshot(extract_claim_string(
            userinfo,
            provider.display_name_claim.as_deref().unwrap_or("name"),
        )),
        preferred_username: normalize_optional_snapshot(extract_claim_string(
            userinfo,
            provider
                .username_claim
                .as_deref()
                .unwrap_or("preferred_username"),
        )),
        tenant: None,
        domain_owner_verified: false,
    })
}

fn identity_namespace(provider: &ExternalAuthProviderConfig) -> Result<String> {
    if let Some(issuer) = provider
        .issuer_url
        .as_deref()
        .map(str::trim)
        .filter(|issuer| !issuer.is_empty())
    {
        return validate_namespace(issuer, "issuer_url");
    }
    let authorization_url =
        require_url(provider.authorization_url.as_deref(), "authorization_url")?;
    let parsed = validate_url(authorization_url, "authorization_url")?;
    validate_namespace(&parsed.origin().ascii_serialization(), "authorization_url")
}

/// The identity namespace taken from the configured `field`: refused like a setting.
fn validate_namespace(value: &str, field: &'static str) -> Result<String> {
    match text_problem(value, OAUTH2_NAMESPACE_MAX_LEN) {
        Some(problem) => Err(ExternalAuthError::invalid(field, problem)),
        None => Ok(value.trim().to_string()),
    }
}

/// Why a required text is unusable: empty, longer than `max_len` bytes, or with a control
/// character.
pub(super) fn text_problem(value: &str, max_len: usize) -> Option<ExternalAuthFieldProblem> {
    let value = value.trim();
    if value.is_empty() {
        Some(ExternalAuthFieldProblem::Empty)
    } else if value.len() > max_len {
        Some(ExternalAuthFieldProblem::TooLong { max_bytes: max_len })
    } else if value.chars().any(char::is_control) {
        Some(ExternalAuthFieldProblem::ContainsControl)
    } else {
        None
    }
}

/// A userinfo claim the driver cannot use.
fn invalid_claim(claim: &'static str) -> ExternalAuthError {
    ExternalAuthError::provider(
        ProviderStep::Userinfo,
        ProviderProblem::InvalidClaim { claim },
    )
}

fn extract_claim_string(value: &Value, claim: &str) -> Option<String> {
    extract_claim_value(value, claim).and_then(|value| match value {
        Value::String(value) => Some(value.trim().to_string()),
        Value::Number(value) => Some(value.to_string()),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    })
}

fn extract_claim_bool(value: &Value, claim: &str) -> Option<bool> {
    extract_claim_value(value, claim).and_then(|value| match value {
        Value::Bool(value) => Some(*value),
        Value::String(value) if value.eq_ignore_ascii_case("true") => Some(true),
        Value::String(value) if value.eq_ignore_ascii_case("false") => Some(false),
        Value::Null | Value::Number(_) | Value::String(_) | Value::Array(_) | Value::Object(_) => {
            None
        }
    })
}

fn extract_claim_value<'a>(value: &'a Value, claim: &str) -> Option<&'a Value> {
    let claim = claim.trim();
    if claim.is_empty() {
        return None;
    }
    if claim.starts_with('/') {
        return value.pointer(claim);
    }
    if let Some(found) = value.get(claim) {
        return Some(found);
    }
    claim
        .split('.')
        .try_fold(value, |current, segment| current.get(segment))
}

fn validate_required_claim(value: &str, claim: &'static str, max_len: usize) -> Result<String> {
    if text_problem(value, max_len).is_some() {
        return Err(invalid_claim(claim));
    }
    Ok(value.trim().to_string())
}

fn normalize_optional_snapshot(value: Option<String>) -> Option<String> {
    value
        .map(|value| {
            value
                .chars()
                .filter(|ch| !ch.is_control())
                .collect::<String>()
        })
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| FreeText::bytes(&value, OAUTH2_SNAPSHOT_MAX_LEN).into_string())
}

#[cfg(test)]
mod tests;
