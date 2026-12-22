//! Generic `OAuth2` authorization-code provider driver.
//!
//! This driver supports manually configured authorization, token, and userinfo endpoints. It owns
//! the shared `OAuth2` mechanics reused by fixed-endpoint providers: PKCE generation, token exchange,
//! userinfo retrieval, safe endpoint diagnostics, and JSON claim extraction with dotted-path and
//! JSON-pointer support.

use crate::flow::EmailVerification;
use aster_forge_oauth::oauth2::{
    AuthorizationRequest, ClientAuthenticationMethod, OAuth2Client, OAuth2Error, TokenResponse,
};
use aster_forge_utils::text::FreeText;
use async_trait::async_trait;
use reqwest::header;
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
struct OAuth2TokenRequest<'a> {
    token_url: &'a str,
    provider: &'a ExternalAuthProviderConfig,
    code: &'a str,
    redirect_uri: &'a str,
    pkce_verifier: &'a str,
    auth_method: Option<ClientAuthenticationMethod>,
}

/// Generic `OAuth2` provider driver with manually configured endpoints.
pub struct OAuth2ProviderDriver;

impl Default for OAuth2ProviderDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl OAuth2ProviderDriver {
    /// Creates a generic `OAuth2` provider driver.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Creates a driver that uses exactly `method` for every token exchange. The default
    /// constructor preserves `client_secret_post` for confidential clients and the public-client
    /// form when no secret is configured.
    #[must_use]
    pub const fn with_client_authentication(
        method: ClientAuthenticationMethod,
    ) -> ConfiguredOAuth2ProviderDriver {
        ConfiguredOAuth2ProviderDriver::new(Some(method))
    }
}

/// `OAuth2` driver bound to an explicit token-endpoint authentication method.
pub struct ConfiguredOAuth2ProviderDriver {
    authentication: Option<ClientAuthenticationMethod>,
}

impl ConfiguredOAuth2ProviderDriver {
    const fn new(authentication: Option<ClientAuthenticationMethod>) -> Self {
        Self { authentication }
    }
}

#[async_trait]
impl ExternalAuthProviderDriver for OAuth2ProviderDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        ConfiguredOAuth2ProviderDriver::new(None).kind()
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        ConfiguredOAuth2ProviderDriver::new(None).descriptor()
    }

    async fn start_authorization(
        &self,
        provider: &ExternalAuthProviderConfig,
        redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        ConfiguredOAuth2ProviderDriver::new(None)
            .start_authorization(provider, redirect_uri)
            .await
    }

    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        ConfiguredOAuth2ProviderDriver::new(None)
            .exchange_callback(provider, callback)
            .await
    }

    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        ConfiguredOAuth2ProviderDriver::new(None)
            .test_provider(provider)
            .await
    }
}

#[async_trait]
impl ExternalAuthProviderDriver for ConfiguredOAuth2ProviderDriver {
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
        validate_url(authorization_url, "authorization_url")?;
        let client = oauth2_client(provider, self.authentication)?;
        let request = AuthorizationRequest::generate()
            .map_err(|error| oauth2_configuration_error(error, "oauth2"))?;
        let authorization_url = client
            .authorization_url(authorization_url, redirect_uri, &provider.scopes, &request)
            .map_err(|error| oauth2_configuration_error(error, "authorization_url"))?;

        Ok(ExternalAuthAuthorizationStart {
            authorization_url,
            state: request.state().to_owned(),
            nonce: None,
            pkce_verifier: Some(request.pkce_verifier().to_owned()),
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
        let token = exchange_code_for_token_with_authentication(
            &http_client,
            provider,
            &callback.code,
            &callback.redirect_uri,
            &pkce_verifier,
            rfc_problem,
            self.authentication,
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

#[cfg_attr(
    all(not(feature = "github"), not(test)),
    expect(
        dead_code,
        reason = "the feature-gated GitHub driver and provider tests reuse the default authentication helper"
    )
)]
pub(super) async fn exchange_code_for_token(
    http_client: &aster_forge_http::HttpClient,
    provider: &ExternalAuthProviderConfig,
    code: &str,
    redirect_uri: &str,
    pkce_verifier: &str,
    rules: ReplyRules,
) -> Result<String> {
    exchange_code_for_token_with_authentication(
        http_client,
        provider,
        code,
        redirect_uri,
        pkce_verifier,
        rules,
        None,
    )
    .await
}

fn oauth2_client(
    provider: &ExternalAuthProviderConfig,
    explicit_authentication: Option<ClientAuthenticationMethod>,
) -> Result<OAuth2Client> {
    let secret = provider
        .client_secret
        .as_deref()
        .map(str::trim)
        .filter(|secret| !secret.is_empty())
        .map(str::to_owned);
    let method = explicit_authentication.unwrap_or_else(|| {
        if secret.is_some() {
            ClientAuthenticationMethod::ClientSecretPost
        } else {
            ClientAuthenticationMethod::PublicClient
        }
    });
    let secret = if method == ClientAuthenticationMethod::PublicClient {
        None
    } else {
        secret
    };
    OAuth2Client::new(provider.client_id.clone(), secret, method).map_err(|error| match error {
        OAuth2Error::InvalidClientId => {
            ExternalAuthError::invalid("client_id", ExternalAuthFieldProblem::Empty)
        }
        OAuth2Error::MissingClientSecret => {
            ExternalAuthError::invalid("client_secret", ExternalAuthFieldProblem::Empty)
        }
        OAuth2Error::InvalidClientSecret => {
            ExternalAuthError::invalid("client_secret", ExternalAuthFieldProblem::ContainsControl)
        }
        OAuth2Error::SecretWithPublicClient => {
            ExternalAuthError::invalid("client_secret", ExternalAuthFieldProblem::NotSupported)
        }
        OAuth2Error::InvalidEndpoint
        | OAuth2Error::InvalidRedirectUri
        | OAuth2Error::InvalidCode
        | OAuth2Error::MissingNonce
        | OAuth2Error::InvalidPkceVerifier
        | OAuth2Error::RandomGenerationFailed
        | OAuth2Error::TokenResponseTooLarge
        | OAuth2Error::InvalidTokenResponse
        | OAuth2Error::MissingAccessToken
        | OAuth2Error::UnsupportedTokenType => {
            ExternalAuthError::invalid("authorization_url", ExternalAuthFieldProblem::NotHttpScheme)
        }
    })
}

fn oauth2_configuration_error(error: OAuth2Error, field: &'static str) -> ExternalAuthError {
    match error {
        OAuth2Error::InvalidRedirectUri => ExternalAuthError::invalid(
            "redirect_uri",
            ExternalAuthFieldProblem::NotUrl(aster_forge_utils::url::UrlParseProblem::Other),
        ),
        OAuth2Error::RandomGenerationFailed => {
            ProviderFailure::new(ProviderStep::TokenExchange, ProviderProblem::Request).into()
        }
        OAuth2Error::InvalidEndpoint
        | OAuth2Error::InvalidClientId
        | OAuth2Error::MissingClientSecret
        | OAuth2Error::SecretWithPublicClient
        | OAuth2Error::InvalidClientSecret
        | OAuth2Error::InvalidCode
        | OAuth2Error::MissingNonce
        | OAuth2Error::InvalidPkceVerifier
        | OAuth2Error::TokenResponseTooLarge
        | OAuth2Error::InvalidTokenResponse
        | OAuth2Error::MissingAccessToken
        | OAuth2Error::UnsupportedTokenType => {
            ExternalAuthError::invalid(field, ExternalAuthFieldProblem::NotHttpScheme)
        }
    }
}

fn oauth2_runtime_error(
    error: OAuth2Error,
    step: ProviderStep,
    stored_field: &'static str,
) -> ExternalAuthError {
    match error {
        OAuth2Error::InvalidPkceVerifier => ExternalAuthError::stored(
            stored_field,
            ExternalAuthFieldProblem::LengthOutOfRange {
                min_bytes: 43,
                max_bytes: 128,
            },
        ),
        OAuth2Error::UnsupportedTokenType => {
            ExternalAuthError::provider(step, ProviderProblem::UnsupportedTokenType)
        }
        OAuth2Error::TokenResponseTooLarge
        | OAuth2Error::InvalidTokenResponse
        | OAuth2Error::InvalidClientId
        | OAuth2Error::MissingClientSecret
        | OAuth2Error::SecretWithPublicClient
        | OAuth2Error::InvalidClientSecret
        | OAuth2Error::InvalidRedirectUri
        | OAuth2Error::InvalidCode
        | OAuth2Error::MissingNonce
        | OAuth2Error::MissingAccessToken => {
            ExternalAuthError::provider(step, ProviderProblem::InvalidResponse)
        }
        OAuth2Error::RandomGenerationFailed | OAuth2Error::InvalidEndpoint => {
            ExternalAuthError::provider(step, ProviderProblem::Request)
        }
    }
}

fn token_response_error(error: OAuth2Error) -> ExternalAuthError {
    match error {
        OAuth2Error::MissingAccessToken => ExternalAuthError::provider(
            ProviderStep::TokenExchange,
            ProviderProblem::MissingField {
                field: "access_token",
            },
        ),
        OAuth2Error::UnsupportedTokenType => ExternalAuthError::provider(
            ProviderStep::TokenExchange,
            ProviderProblem::UnsupportedTokenType,
        ),
        OAuth2Error::InvalidClientId
        | OAuth2Error::MissingClientSecret
        | OAuth2Error::SecretWithPublicClient
        | OAuth2Error::InvalidClientSecret
        | OAuth2Error::InvalidEndpoint
        | OAuth2Error::InvalidRedirectUri
        | OAuth2Error::InvalidCode
        | OAuth2Error::MissingNonce
        | OAuth2Error::InvalidPkceVerifier
        | OAuth2Error::RandomGenerationFailed
        | OAuth2Error::TokenResponseTooLarge
        | OAuth2Error::InvalidTokenResponse => ExternalAuthError::provider(
            ProviderStep::TokenExchange,
            ProviderProblem::InvalidResponse,
        ),
    }
}

async fn exchange_code_for_token_with_authentication(
    http_client: &aster_forge_http::HttpClient,
    provider: &ExternalAuthProviderConfig,
    code: &str,
    redirect_uri: &str,
    pkce_verifier: &str,
    rules: ReplyRules,
    explicit_authentication: Option<ClientAuthenticationMethod>,
) -> Result<String> {
    let result = async {
        let token_url = require_url(provider.token_url.as_deref(), "token_url")?;
        validate_url(token_url, "token_url")?;
        let token_request = OAuth2TokenRequest {
            token_url,
            provider,
            code,
            redirect_uri,
            pkce_verifier,
            auth_method: explicit_authentication,
        };
        let response = send_token_request(http_client, token_request).await?;
        let body = Replies::new(provider, rules).token_reply(response).await?;
        let token_response = TokenResponse::parse(&body).map_err(token_response_error)?;
        Ok(token_response.access_token().to_owned())
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::TokenExchange, result)
}

async fn send_token_request(
    http_client: &aster_forge_http::HttpClient,
    token_request: OAuth2TokenRequest<'_>,
) -> Result<reqwest::Response> {
    let client = oauth2_client(token_request.provider, token_request.auth_method)?;
    let request = client
        .token_request(
            token_request.token_url,
            token_request.code,
            token_request.redirect_uri,
            token_request.pkce_verifier,
        )
        .map_err(|error| {
            oauth2_runtime_error(error, ProviderStep::TokenExchange, "pkce_verifier")
        })?;
    let mut builder = http_client
        .post(request.url())
        .header(header::ACCEPT, "application/json")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(request.form_body().to_owned());
    if let Some(authorization) = request.authorization_header() {
        builder = builder.header(header::AUTHORIZATION, authorization);
    }
    builder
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
