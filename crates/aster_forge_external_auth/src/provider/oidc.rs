//! Generic `OpenID` Connect Authorization Code provider driver.

use crate::flow::EmailVerification;
use aster_forge_oauth::oauth2::{ClientAuthenticationMethod, OAuth2Error, TokenResponse};
use aster_forge_oauth::oidc::{
    ExactIssuer, IssuerPolicy, OidcClient, OidcClientSettings, OidcError, OidcRuntime,
    ProviderMetadata, VerifiedIdToken,
};
use aster_forge_utils::text::FreeText;
use aster_forge_utils::time::{SystemClock, TimeSource};
use async_trait::async_trait;
use reqwest::header;
use std::sync::Arc;
use url::Url;

use crate::provider::{ExternalAuthProtocol, ExternalAuthProviderKind};
use crate::{
    ExternalAuthError, ExternalAuthFieldProblem, ProviderFailure, ProviderProblem, ProviderStep,
    Result,
};

use super::endpoint::{Replies, ReplyRules, request_failed, rfc_problem};

use crate::{
    flow::{ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile},
    provider::{
        ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
        ExternalAuthProviderTestCheck, ExternalAuthProviderTestResult,
    },
};

const OIDC_ISSUER_MAX_LEN: usize = 512;
const OIDC_SUBJECT_MAX_LEN: usize = 255;
const OIDC_SNAPSHOT_MAX_LEN: usize = 255;
const TOKEN_ENDPOINT_TIMEOUT_SECS: u64 = 15;

pub(super) struct OidcHttpClient {
    pub(super) client: aster_forge_http::HttpClient,
}

/// Generic `OpenID` Connect provider driver.
pub struct OidcProviderDriver {
    runtime: Arc<OidcRuntime>,
    authentication: Option<ClientAuthenticationMethod>,
}

impl Default for OidcProviderDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl OidcProviderDriver {
    /// Creates a generic OIDC driver over the process wall clock.
    ///
    /// Products with deterministic clock requirements should construct the registry with
    /// [`crate::provider::ExternalAuthProviderRegistry::new_with_time_source`] instead.
    #[must_use]
    pub fn new() -> Self {
        Self::new_with_time_source(Arc::new(SystemClock))
    }

    /// Creates a generic OIDC driver over `time_source`.
    #[must_use]
    pub fn new_with_time_source(time_source: Arc<dyn TimeSource>) -> Self {
        Self {
            runtime: Arc::new(OidcRuntime::new(time_source)),
            authentication: None,
        }
    }

    /// Creates a driver sharing protocol runtime state with other drivers.
    #[must_use]
    pub fn with_runtime(runtime: Arc<OidcRuntime>) -> Self {
        Self {
            runtime,
            authentication: None,
        }
    }

    /// Overrides the token-endpoint authentication method for this driver.
    ///
    /// The default remains `client_secret_basic` when a secret is configured and Public Client
    /// otherwise. No method is retried after a failed exchange.
    #[must_use]
    pub fn with_client_authentication(mut self, method: ClientAuthenticationMethod) -> Self {
        self.authentication = Some(method);
        self
    }
}

#[async_trait]
impl ExternalAuthProviderDriver for OidcProviderDriver {
    fn kind(&self) -> ExternalAuthProviderKind {
        ExternalAuthProviderKind::Oidc
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        ExternalAuthProviderDescriptor {
            kind: ExternalAuthProviderKind::Oidc,
            protocol: ExternalAuthProtocol::Oidc,
            display_name: "OpenID Connect",
            description: "OpenID Connect authorization-code sign-in with discovery, PKCE, nonce and ID token validation.",
            default_scopes: "openid email profile",
            issuer_url_required: true,
            manual_endpoint_configuration_supported: false,
            authorization_url_required: false,
            token_url_required: false,
            userinfo_url_required: false,
            supports_discovery: true,
            supports_pkce: true,
            supports_email_verified_claim: true,
        }
    }

    async fn start_authorization(
        &self,
        provider: &ExternalAuthProviderConfig,
        redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        let result = async {
            let policy: Arc<dyn IssuerPolicy> = Arc::new(ExactIssuer);
            let client = oidc_client(
                provider,
                Arc::clone(&self.runtime),
                policy,
                self.authentication,
            )?;
            let metadata = client.discover().await.map_err(protocol_error)?;
            let start = client
                .start_authorization(&metadata, redirect_uri)
                .map_err(protocol_error)?;
            Ok(ExternalAuthAuthorizationStart {
                authorization_url: start.authorization_url().to_owned(),
                state: start.state().to_owned(),
                nonce: Some(start.nonce().to_owned()),
                pkce_verifier: Some(start.pkce_verifier().to_owned()),
            })
        }
        .await;
        super::logged_step(provider.provider_kind, ProviderStep::Discovery, result)
    }

    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        exchange_profile(
            provider,
            callback,
            rfc_problem,
            Arc::clone(&self.runtime),
            Arc::new(ExactIssuer),
            self.authentication,
        )
        .await
    }

    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        let result = async {
            let policy: Arc<dyn IssuerPolicy> = Arc::new(ExactIssuer);
            let client = oidc_client(
                provider,
                Arc::clone(&self.runtime),
                policy,
                self.authentication,
            )?;
            let metadata = client.discover().await.map_err(protocol_error)?;
            let jwks_key_count = client
                .jwks_key_count(&metadata)
                .await
                .map_err(protocol_error)?;
            Ok(provider_test_result(
                "OpenID Connect",
                &metadata,
                jwks_key_count,
                "OIDC discovery metadata was loaded",
            ))
        }
        .await;
        super::logged_step(provider.provider_kind, ProviderStep::Discovery, result)
    }
}

fn provider_test_result(
    display_name: &str,
    metadata: &ProviderMetadata,
    jwks_key_count: usize,
    discovery_message: &str,
) -> ExternalAuthProviderTestResult {
    ExternalAuthProviderTestResult {
        provider: display_name.to_owned(),
        issuer: Some(metadata.issuer().to_owned()),
        authorization_endpoint: Some(metadata.authorization_endpoint().to_owned()),
        token_endpoint: Some(metadata.token_endpoint().to_owned()),
        userinfo_endpoint: metadata.userinfo_endpoint().map(str::to_owned),
        jwks_key_count: Some(jwks_key_count),
        checks: vec![
            ExternalAuthProviderTestCheck {
                name: "discovery".to_owned(),
                success: true,
                message: discovery_message.to_owned(),
            },
            ExternalAuthProviderTestCheck {
                name: "jwks".to_owned(),
                success: true,
                message: format!("JWKS contains {jwks_key_count} key(s)"),
            },
        ],
    }
}

/// Runs the OIDC callback exchange with a provider-specific issuer policy.
pub(super) async fn exchange_profile(
    provider: &ExternalAuthProviderConfig,
    callback: ExternalAuthCallback,
    rules: ReplyRules,
    runtime: Arc<OidcRuntime>,
    policy: Arc<dyn IssuerPolicy>,
    authentication: Option<ClientAuthenticationMethod>,
) -> Result<ExternalAuthProfile> {
    let result = async {
        let verified =
            exchange_verified_inner(provider, callback, rules, runtime, policy, authentication)
                .await?;
        profile_from_id_token(&verified)
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::TokenExchange, result)
}

/// Performs the same complete validation and returns the verified token for provider adapters
/// whose identity policy needs signed extension claims.
#[cfg_attr(
    not(feature = "microsoft"),
    expect(
        dead_code,
        reason = "the feature-gated Microsoft adapter consumes verified-token extension claims"
    )
)]
pub(super) async fn exchange_verified(
    provider: &ExternalAuthProviderConfig,
    callback: ExternalAuthCallback,
    rules: ReplyRules,
    runtime: Arc<OidcRuntime>,
    policy: Arc<dyn IssuerPolicy>,
) -> Result<VerifiedIdToken> {
    let result = exchange_verified_inner(provider, callback, rules, runtime, policy, None).await;
    super::logged_step(provider.provider_kind, ProviderStep::TokenExchange, result)
}

async fn exchange_verified_inner(
    provider: &ExternalAuthProviderConfig,
    callback: ExternalAuthCallback,
    rules: ReplyRules,
    runtime: Arc<OidcRuntime>,
    policy: Arc<dyn IssuerPolicy>,
    authentication: Option<ClientAuthenticationMethod>,
) -> Result<VerifiedIdToken> {
    let nonce = callback.nonce.as_deref().ok_or(ExternalAuthError::stored(
        "nonce",
        ExternalAuthFieldProblem::Missing,
    ))?;
    let pkce_verifier = callback
        .pkce_verifier
        .as_deref()
        .ok_or(ExternalAuthError::stored(
            "pkce_verifier",
            ExternalAuthFieldProblem::Missing,
        ))?;
    validate_stored_redirect_uri(&callback.redirect_uri)?;

    let client = oidc_client(provider, runtime, policy, authentication)?;
    let metadata = client.discover().await.map_err(protocol_error)?;
    let request = client
        .token_request(
            &metadata,
            &callback.code,
            &callback.redirect_uri,
            pkce_verifier,
        )
        .map_err(protocol_error)?;
    let http = oidc_http_client(provider)?.client;
    let response = send_token_request(&http, &request).await?;
    if response.status().is_success() {
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim);
        if response.status().as_u16() != 200
            || !content_type.is_some_and(|value| value.eq_ignore_ascii_case("application/json"))
        {
            return Err(ExternalAuthError::provider(
                ProviderStep::TokenExchange,
                ProviderProblem::InvalidResponse,
            ));
        }
    }
    let body = Replies::new(provider, rules).token_reply(response).await?;
    let token_response = TokenResponse::parse(&body).map_err(token_response_error)?;
    let id_token = token_response
        .id_token()
        .ok_or(ExternalAuthError::provider(
            ProviderStep::TokenExchange,
            ProviderProblem::MissingField { field: "id_token" },
        ))?;
    client
        .validate_id_token(&metadata, id_token, token_response.access_token(), nonce)
        .await
        .map_err(protocol_error)
}

async fn send_token_request(
    http: &aster_forge_http::HttpClient,
    request: &aster_forge_oauth::oauth2::TokenRequest,
) -> Result<reqwest::Response> {
    let mut builder = http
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

pub(super) fn oidc_http_client(provider: &ExternalAuthProviderConfig) -> Result<OidcHttpClient> {
    if let Some(client) = &provider.outbound_http_client {
        return Ok(OidcHttpClient {
            client: client.clone(),
        });
    }
    let client = crate::default_outbound_http_client(
        provider,
        std::time::Duration::from_secs(TOKEN_ENDPOINT_TIMEOUT_SECS),
    )?;
    Ok(OidcHttpClient { client })
}

pub(super) fn oidc_client(
    provider: &ExternalAuthProviderConfig,
    runtime: Arc<OidcRuntime>,
    policy: Arc<dyn IssuerPolicy>,
    explicit_authentication: Option<ClientAuthenticationMethod>,
) -> Result<OidcClient> {
    let http = oidc_http_client(provider)?.client;
    let secret = provider
        .client_secret
        .as_deref()
        .filter(|secret| !secret.is_empty())
        .map(str::to_owned);
    let (secret, authentication_method) = if let Some(method) = explicit_authentication {
        let secret = if method == ClientAuthenticationMethod::PublicClient {
            None
        } else {
            secret
        };
        (secret, method)
    } else if secret.is_some() {
        (secret, ClientAuthenticationMethod::ClientSecretBasic)
    } else {
        (None, ClientAuthenticationMethod::PublicClient)
    };
    let settings = OidcClientSettings {
        issuer: provider.require_issuer_url()?.to_owned(),
        client_id: provider.client_id.clone(),
        client_secret: secret,
        authentication_method,
        scopes: oidc_scopes(&provider.scopes),
    };
    OidcClient::new(settings, http, runtime, policy).map_err(protocol_error)
}

fn oidc_scopes(configured: &str) -> String {
    let configured = configured.trim();
    if configured.is_empty() {
        return "openid".to_owned();
    }
    if configured.split_whitespace().any(|scope| scope == "openid") {
        configured.to_owned()
    } else {
        format!("openid {configured}")
    }
}

/// Validates the redirect URI saved with the authorization request before network I/O.
pub(super) fn validate_stored_redirect_uri(redirect_uri: &str) -> Result<()> {
    let parsed = Url::parse(redirect_uri).map_err(|error| {
        ExternalAuthError::stored(
            "redirect_uri",
            ExternalAuthFieldProblem::NotUrl(error.into()),
        )
    })?;
    if parsed.scheme().is_empty() || parsed.fragment().is_some() {
        return Err(ExternalAuthError::stored(
            "redirect_uri",
            ExternalAuthFieldProblem::NotUrl(aster_forge_utils::url::UrlParseProblem::Other),
        ));
    }
    Ok(())
}

fn validate_oidc_required_claim(
    value: &str,
    claim: &'static str,
    max_len: usize,
) -> Result<String> {
    if value.is_empty() || value.len() > max_len || value.chars().any(char::is_control) {
        return Err(invalid_claim(claim));
    }
    Ok(value.to_owned())
}

fn invalid_claim(claim: &'static str) -> ExternalAuthError {
    ExternalAuthError::provider(
        ProviderStep::IdToken,
        ProviderProblem::InvalidClaim { claim },
    )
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
        .map(|value| FreeText::bytes(&value, OIDC_SNAPSHOT_MAX_LEN).into_string())
}

/// Maps only an already verified ID token into the provider profile contract.
pub(super) fn profile_from_id_token(claims: &VerifiedIdToken) -> Result<ExternalAuthProfile> {
    let display_name = normalize_optional_snapshot(
        claims
            .name()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
    );
    let preferred_username = normalize_optional_snapshot(
        claims
            .preferred_username()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
    );
    let email = claims
        .email()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(email) = email.as_deref() {
        #[expect(
            clippy::map_err_ignore,
            reason = "the email validation error contains the address and must not reach an error"
        )]
        aster_forge_validation::email::validate_email(email).map_err(|_| invalid_claim("email"))?;
    }

    Ok(ExternalAuthProfile {
        identity_namespace: validate_oidc_required_claim(
            claims.issuer(),
            "issuer",
            OIDC_ISSUER_MAX_LEN,
        )?,
        subject: validate_oidc_required_claim(claims.subject(), "subject", OIDC_SUBJECT_MAX_LEN)?,
        email,
        email_verification: if claims.email_verified() == Some(true) {
            EmailVerification::Verified
        } else {
            EmailVerification::Unverified
        },
        display_name,
        preferred_username,
        tenant: None,
        domain_owner_verified: false,
    })
}

pub(super) fn protocol_error(error: OidcError) -> ExternalAuthError {
    let (step, problem) = match error {
        OidcError::OAuth(error) => return oauth_error(error),
        OidcError::InvalidScopes => {
            return ExternalAuthError::invalid("scopes", ExternalAuthFieldProblem::ContainsControl);
        }
        OidcError::MetadataRequest => (ProviderStep::Discovery, ProviderProblem::Request),
        OidcError::MetadataStatus(status) => (
            ProviderStep::Discovery,
            ProviderProblem::Status {
                status,
                error_code: None,
            },
        ),
        OidcError::MetadataTooLarge | OidcError::InvalidMetadata => {
            (ProviderStep::Discovery, ProviderProblem::InvalidResponse)
        }
        OidcError::DiscoveryIssuerMismatch => {
            (ProviderStep::Discovery, ProviderProblem::IssuerMismatch)
        }
        OidcError::JwksRequest => (ProviderStep::Jwks, ProviderProblem::Request),
        OidcError::JwksStatus(status) => (
            ProviderStep::Jwks,
            ProviderProblem::Status {
                status,
                error_code: None,
            },
        ),
        OidcError::JwksTooLarge | OidcError::InvalidJwks | OidcError::JwksRefreshThrottled => {
            (ProviderStep::Jwks, ProviderProblem::InvalidResponse)
        }
        OidcError::IssuerMismatch => (ProviderStep::IdToken, ProviderProblem::IssuerMismatch),
        OidcError::InvalidClaim(claim) => (
            ProviderStep::IdToken,
            ProviderProblem::InvalidClaim { claim },
        ),
        OidcError::MissingClaim(claim) => (
            ProviderStep::IdToken,
            ProviderProblem::MissingField { field: claim },
        ),
        OidcError::InvalidUserInfoSubject | OidcError::UserInfoSubjectMismatch => (
            ProviderStep::Userinfo,
            ProviderProblem::InvalidClaim { claim: "subject" },
        ),
        OidcError::ClockBeforeUnixEpoch => (ProviderStep::IdToken, ProviderProblem::Request),
        OidcError::JwksKeyNotFound
        | OidcError::JwksAmbiguousKey
        | OidcError::JwksInvalidKey
        | OidcError::MalformedIdToken
        | OidcError::IdTokenTooLarge
        | OidcError::InvalidJoseHeader
        | OidcError::UnsupportedAlgorithm
        | OidcError::AlgorithmNotAllowed
        | OidcError::InvalidSignatureEncoding
        | OidcError::InvalidSignature
        | OidcError::MalformedClaims
        | OidcError::AudienceMismatch
        | OidcError::AuthorizedPartyMismatch
        | OidcError::Expired
        | OidcError::IssuedInFuture
        | OidcError::IssuedTooLongAgo
        | OidcError::NotYetValid
        | OidcError::NonceMismatch
        | OidcError::AccessTokenHashMismatch
        | OidcError::AccessTokenHashUnsupported => {
            (ProviderStep::IdToken, ProviderProblem::IdTokenRejected)
        }
    };
    ProviderFailure::new(step, problem).with_raw(error).into()
}

fn oauth_error(error: OAuth2Error) -> ExternalAuthError {
    match error {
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
        OAuth2Error::InvalidRedirectUri => ExternalAuthError::invalid(
            "redirect_uri",
            ExternalAuthFieldProblem::NotUrl(aster_forge_utils::url::UrlParseProblem::Other),
        ),
        OAuth2Error::RandomGenerationFailed => {
            ProviderFailure::new(ProviderStep::TokenExchange, ProviderProblem::Request).into()
        }
        OAuth2Error::InvalidEndpoint
        | OAuth2Error::InvalidCode
        | OAuth2Error::MissingNonce
        | OAuth2Error::InvalidPkceVerifier
        | OAuth2Error::TokenResponseTooLarge
        | OAuth2Error::InvalidTokenResponse
        | OAuth2Error::MissingAccessToken
        | OAuth2Error::UnsupportedTokenType => ExternalAuthError::provider(
            ProviderStep::TokenExchange,
            ProviderProblem::InvalidResponse,
        ),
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
