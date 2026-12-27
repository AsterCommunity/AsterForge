//! Generic `OpenID` Connect provider driver.
//!
//! The driver uses OIDC discovery, PKCE, nonce validation, and ID-token verification through the
//! `openidconnect` crate. Dedicated OIDC providers can reuse its client-building and profile
//! extraction helpers while applying their own issuer and claim defaults.

use crate::flow::EmailVerification;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use aster_forge_utils::text::FreeText;
use async_trait::async_trait;
use openidconnect::core::{
    CoreAuthDisplay, CoreAuthPrompt, CoreAuthenticationFlow, CoreErrorResponseType,
    CoreGenderClaim, CoreJsonWebKey, CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm,
    CoreProviderMetadata, CoreRevocableToken, CoreRevocationErrorResponse,
    CoreTokenIntrospectionResponse, CoreTokenType,
};
use openidconnect::{
    AdditionalClaims, AsyncHttpClient, AuthorizationCode, Client, ClientId, ClientSecret,
    CsrfToken, EmptyExtraTokenFields, HttpRequest, HttpResponse, IdTokenClaims, IdTokenFields,
    IssuerUrl, Nonce, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope,
    StandardErrorResponse, StandardTokenResponse,
};
use openidconnect::{EndpointMaybeSet, EndpointNotSet, EndpointSet};
use serde::{Deserialize, Serialize};

use super::claims::extract_claim_bool;

use crate::provider::{ExternalAuthProtocol, ExternalAuthProviderKind};
use crate::{
    ExternalAuthError, ExternalAuthFieldProblem, ProviderFailure, ProviderProblem, ProviderStep,
    Result,
};

use super::endpoint::{
    RESPONSE_MAX_BYTES, Replies, ReplyRules, request_failed, rfc_problem, transport_problem,
};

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

pub(super) struct OidcHttpClient {
    client: aster_forge_http::HttpClient,
}

impl OidcHttpClient {
    #[cfg(feature = "microsoft")]
    pub(super) fn http(&self) -> &aster_forge_http::HttpClient {
        &self.client
    }
}

impl<'client> AsyncHttpClient<'client> for OidcHttpClient {
    type Error = aster_forge_http::BufferedHttpError;
    type Future = Pin<
        Box<
            dyn Future<Output = std::result::Result<HttpResponse, Self::Error>>
                + Send
                + Sync
                + 'client,
        >,
    >;

    fn call(&'client self, request: HttpRequest) -> Self::Future {
        Box::pin(aster_forge_http::execute_reqwest_buffered_limited(
            &self.client,
            request,
            RESPONSE_MAX_BYTES,
        ))
    }
}

/// The HTTP client of a token exchange. It reads the reply itself, with the provider's reply
/// rules, because `oauth2` drops the HTTP status of every failed one, and returns a failed reply as
/// the call's error: the failure belongs to that one request, so concurrent sign-ins share no
/// state.
struct TokenEndpointClient<'a> {
    http: aster_forge_http::HttpClient,
    replies: Replies<'a>,
}

impl TokenEndpointClient<'_> {
    async fn send(
        &self,
        request: HttpRequest,
    ) -> std::result::Result<HttpResponse, ProviderFailure> {
        let failed = |error| request_failed(ProviderStep::TokenExchange, error);
        let request = reqwest::Request::try_from(request).map_err(failed)?;
        let response = self.http.execute(request).await.map_err(failed)?;
        let status = response.status();
        let headers = response.headers().clone();
        let mut reply = HttpResponse::new(self.replies.token_reply(response).await?);
        *reply.status_mut() = status;
        *reply.headers_mut() = headers;
        Ok(reply)
    }
}

impl<'client> AsyncHttpClient<'client> for TokenEndpointClient<'_> {
    type Error = ProviderFailure;
    type Future = Pin<
        Box<
            dyn Future<Output = std::result::Result<HttpResponse, Self::Error>>
                + Send
                + Sync
                + 'client,
        >,
    >;

    fn call(&'client self, request: HttpRequest) -> Self::Future {
        Box::pin(self.send(request))
    }
}

/// Claims beyond the standard set, kept raw so `email_verified_claim` can name any of them.
#[derive(Debug, Default, Deserialize, Serialize)]
pub(super) struct OidcAdditionalClaims(pub(super) BTreeMap<String, serde_json::Value>);

impl AdditionalClaims for OidcAdditionalClaims {}

pub(super) type OidcIdTokenClaims = IdTokenClaims<OidcAdditionalClaims, CoreGenderClaim>;
pub(super) type OidcIdTokenFields = IdTokenFields<
    OidcAdditionalClaims,
    EmptyExtraTokenFields,
    CoreGenderClaim,
    CoreJweContentEncryptionAlgorithm,
    CoreJwsSigningAlgorithm,
>;
pub(super) type OidcTokenResponse = StandardTokenResponse<OidcIdTokenFields, CoreTokenType>;

/// The `OpenID` Connect client, keeping non-standard ID token claims for the configured overrides.
pub(super) type OidcClient = Client<
    OidcAdditionalClaims,
    CoreAuthDisplay,
    CoreGenderClaim,
    CoreJweContentEncryptionAlgorithm,
    CoreJsonWebKey,
    CoreAuthPrompt,
    StandardErrorResponse<CoreErrorResponseType>,
    OidcTokenResponse,
    CoreTokenIntrospectionResponse,
    CoreRevocableToken,
    CoreRevocationErrorResponse,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

/// Generic `OpenID` Connect provider driver.
#[derive(Default)]
pub struct OidcProviderDriver;

impl OidcProviderDriver {
    /// Creates a generic `OpenID` Connect provider driver.
    #[must_use]
    pub fn new() -> Self {
        Self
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
        let client = build_client(provider, redirect_uri).await?;
        Ok(start_authorization_with_oidc_client(provider, &client))
    }

    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        exchange_profile(provider, callback, rfc_problem).await
    }

    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        let metadata = discover_provider(provider).await?;
        let token_endpoint = metadata
            .token_endpoint()
            .ok_or(ExternalAuthError::provider(
                ProviderStep::Discovery,
                ProviderProblem::MissingField {
                    field: "token_endpoint",
                },
            ))?;
        let authorization_endpoint = metadata.authorization_endpoint().as_str().to_string();
        let token_endpoint = token_endpoint.as_str().to_string();
        let jwks_key_count = metadata.jwks().keys().len();
        Ok(ExternalAuthProviderTestResult {
            provider: self.descriptor().display_name.to_string(),
            issuer: Some(metadata.issuer().as_str().to_string()),
            authorization_endpoint: Some(authorization_endpoint),
            token_endpoint: Some(token_endpoint),
            userinfo_endpoint: metadata
                .userinfo_endpoint()
                .map(|url| url.as_str().to_string()),
            jwks_key_count: Some(jwks_key_count),
            checks: vec![
                ExternalAuthProviderTestCheck {
                    name: "discovery".to_string(),
                    success: true,
                    message: "OIDC discovery metadata was loaded".to_string(),
                },
                ExternalAuthProviderTestCheck {
                    name: "jwks".to_string(),
                    success: true,
                    message: format!("JWKS contains {jwks_key_count} key(s)"),
                },
            ],
        })
    }
}

/// The OIDC sign-in: discovery, the token exchange read with `rules`, and the ID token check.
/// Google reuses it with its own reply rules.
pub(super) async fn exchange_profile(
    provider: &ExternalAuthProviderConfig,
    callback: ExternalAuthCallback,
    rules: ReplyRules,
) -> Result<ExternalAuthProfile> {
    let result = async {
        let (nonce, pkce_verifier) = stored_nonce_and_verifier(&callback)?;
        // The stored redirect URI is checked as stored state before it builds the client.
        let redirect_uri = stored_redirect_uri(&callback.redirect_uri)?;
        let client = build_client(provider, &callback.redirect_uri).await?;
        let token_response = exchange_code(
            provider,
            &client,
            callback.code,
            pkce_verifier,
            redirect_uri,
            rules,
        )
        .await?;

        let id_token =
            token_response
                .extra_fields()
                .id_token()
                .ok_or(ExternalAuthError::provider(
                    ProviderStep::TokenExchange,
                    ProviderProblem::MissingField { field: "id_token" },
                ))?;
        let verifier = client.id_token_verifier();
        let nonce = Nonce::new(nonce);
        let claims = id_token
            .claims(&verifier, &nonce)
            .map_err(id_token_rejected)?;
        let profile = profile_from_id_token(provider, claims)?;
        if profile.identity_namespace != provider.require_issuer_url()? {
            return Err(ExternalAuthError::provider(
                ProviderStep::IdToken,
                ProviderProblem::IssuerMismatch,
            ));
        }
        Ok(profile)
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::TokenExchange, result)
}

pub(super) fn start_authorization_with_oidc_client(
    provider: &ExternalAuthProviderConfig,
    client: &OidcClient,
) -> ExternalAuthAuthorizationStart {
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

    let mut request = client
        .authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .set_pkce_challenge(pkce_challenge);

    for scope in provider.scopes.split_whitespace() {
        if scope != "openid" {
            request = request.add_scope(Scope::new(scope.to_string()));
        }
    }

    let (authorization_url, csrf_state, nonce) = request.url();
    ExternalAuthAuthorizationStart {
        authorization_url: authorization_url.to_string(),
        state: csrf_state.secret().clone(),
        nonce: Some(nonce.secret().clone()),
        pkce_verifier: Some(pkce_verifier.secret().clone()),
    }
}

pub(super) fn oidc_http_client(provider: &ExternalAuthProviderConfig) -> Result<OidcHttpClient> {
    if let Some(client) = &provider.outbound_http_client {
        return Ok(OidcHttpClient {
            client: client.clone(),
        });
    }
    let client = crate::default_outbound_http_client(provider, std::time::Duration::from_secs(15))?;
    Ok(OidcHttpClient { client })
}

pub(super) async fn build_client(
    provider: &ExternalAuthProviderConfig,
    redirect_uri: &str,
) -> Result<OidcClient> {
    let metadata = discover_provider(provider).await?;
    let client_secret = provider
        .client_secret
        .clone()
        .filter(|secret| !secret.is_empty())
        .map(ClientSecret::new);
    let redirect_uri = redirect_url(redirect_uri)?;
    Ok(OidcClient::from_provider_metadata(
        metadata,
        ClientId::new(provider.client_id.clone()),
        client_secret,
    )
    .set_redirect_uri(redirect_uri))
}

pub(super) async fn discover_provider(
    provider: &ExternalAuthProviderConfig,
) -> Result<CoreProviderMetadata> {
    let result = async {
        let http_client = oidc_http_client(provider)?;
        let issuer =
            IssuerUrl::new(provider.require_issuer_url()?.to_string()).map_err(|error| {
                ExternalAuthError::invalid(
                    "issuer_url",
                    ExternalAuthFieldProblem::NotUrl(error.into()),
                )
            })?;
        CoreProviderMetadata::discover_async(issuer, &http_client)
            .await
            .map_err(|error| discovery_failed(ProviderStep::Discovery, error))
    }
    .await;
    super::logged_step(provider.provider_kind, ProviderStep::Discovery, result)
}

/// The nonce and PKCE verifier the product stored for a callback.
pub(super) fn stored_nonce_and_verifier(
    callback: &ExternalAuthCallback,
) -> Result<(String, String)> {
    let nonce = callback.nonce.clone().ok_or(ExternalAuthError::stored(
        "nonce",
        ExternalAuthFieldProblem::Missing,
    ))?;
    let pkce_verifier = callback
        .pkce_verifier
        .clone()
        .ok_or(ExternalAuthError::stored(
            "pkce_verifier",
            ExternalAuthFieldProblem::Missing,
        ))?;
    Ok((nonce, pkce_verifier))
}

/// The redirect URI the product stored for a callback.
pub(super) fn stored_redirect_uri(redirect_uri: &str) -> Result<RedirectUrl> {
    RedirectUrl::new(redirect_uri.to_string()).map_err(|error| {
        ExternalAuthError::stored(
            "redirect_uri",
            ExternalAuthFieldProblem::NotUrl(error.into()),
        )
    })
}

/// The redirect URI the product passed to start a sign-in.
pub(super) fn redirect_url(redirect_uri: &str) -> Result<RedirectUrl> {
    RedirectUrl::new(redirect_uri.to_string()).map_err(|error| {
        ExternalAuthError::invalid(
            "redirect_uri",
            ExternalAuthFieldProblem::NotUrl(error.into()),
        )
    })
}

/// The provider metadata has no token endpoint.
fn no_token_endpoint(error: openidconnect::ConfigurationError) -> ExternalAuthError {
    ProviderFailure::new(
        ProviderStep::Discovery,
        ProviderProblem::MissingField {
            field: "token_endpoint",
        },
    )
    .with_raw(error)
    .into()
}

/// A failed discovery or JWKS fetch, classified by `openidconnect`'s variant.
pub(super) fn discovery_failed(
    step: ProviderStep,
    error: openidconnect::DiscoveryError<aster_forge_http::BufferedHttpError>,
) -> ExternalAuthError {
    let problem = match &error {
        openidconnect::DiscoveryError::Request(error) => transport_problem(error),
        openidconnect::DiscoveryError::Response(status, _, _) if !status.is_success() => {
            ProviderProblem::Status {
                status: status.as_u16(),
                error_code: None,
            }
        }
        // `openidconnect` reports only an issuer mismatch as a validation error.
        openidconnect::DiscoveryError::Validation(_) => ProviderProblem::IssuerMismatch,
        // `Response` with a success status (a wrong content type), `Parse`, `UrlParse`, `Other`
        // and any variant `openidconnect` adds (the enum is non-exhaustive).
        openidconnect::DiscoveryError::Other(_)
        | openidconnect::DiscoveryError::Parse(_)
        | openidconnect::DiscoveryError::Response(..)
        | openidconnect::DiscoveryError::UrlParse(_)
        | _ => ProviderProblem::InvalidResponse,
    };
    ProviderFailure::new(step, problem).with_raw(error).into()
}

/// Exchanges the authorization code for tokens.
pub(super) async fn exchange_code(
    provider: &ExternalAuthProviderConfig,
    client: &OidcClient,
    code: String,
    pkce_verifier: String,
    redirect_uri: RedirectUrl,
    rules: ReplyRules,
) -> Result<OidcTokenResponse> {
    let http_client = TokenEndpointClient {
        http: oidc_http_client(provider)?.client,
        replies: Replies::new(provider, rules),
    };
    client
        .exchange_code(AuthorizationCode::new(code))
        .map_err(no_token_endpoint)?
        .set_pkce_verifier(PkceCodeVerifier::new(pkce_verifier))
        .set_redirect_uri(Cow::Owned(redirect_uri))
        .request_async(&http_client)
        .await
        .map_err(|error| match error {
            openidconnect::RequestTokenError::Request(failure) => failure.into(),
            // `TokenEndpointClient` passes on success replies only, so this one is not a token
            // response.
            error @ (openidconnect::RequestTokenError::ServerResponse(_)
            | openidconnect::RequestTokenError::Parse(..)
            | openidconnect::RequestTokenError::Other(_)) => ProviderFailure::new(
                ProviderStep::TokenExchange,
                ProviderProblem::InvalidResponse,
            )
            .with_raw(error)
            .into(),
        })
}

/// The ID token failed `openidconnect`'s signature, audience, expiry or nonce check.
pub(super) fn id_token_rejected(
    error: openidconnect::ClaimsVerificationError,
) -> ExternalAuthError {
    ProviderFailure::new(ProviderStep::IdToken, ProviderProblem::IdTokenRejected)
        .with_raw(error)
        .into()
}

fn validate_oidc_required_claim(
    value: &str,
    claim: &'static str,
    max_len: usize,
) -> Result<String> {
    if value.is_empty() || value.len() > max_len || value.chars().any(char::is_control) {
        return Err(invalid_claim(claim));
    }
    Ok(value.to_string())
}

/// An ID token claim the driver cannot use.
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

pub(super) fn profile_from_id_token(
    provider: &ExternalAuthProviderConfig,
    claims: &OidcIdTokenClaims,
) -> Result<ExternalAuthProfile> {
    let display_name = normalize_optional_snapshot(
        claims
            .name()
            .and_then(|claim| claim.get(None))
            .map(|name| name.as_str().to_string()),
    );
    let preferred_username = normalize_optional_snapshot(
        claims
            .preferred_username()
            .map(|username| username.as_str().to_string()),
    );
    let email = claims
        .email()
        .map(|email| email.as_str().trim().to_string())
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
        identity_namespace: validate_oidc_required_claim(
            claims.issuer().as_str(),
            "issuer",
            OIDC_ISSUER_MAX_LEN,
        )?,
        subject: validate_oidc_required_claim(
            claims.subject().as_str(),
            "subject",
            OIDC_SUBJECT_MAX_LEN,
        )?,
        email,
        email_verification: email_verification(provider, claims),
        display_name,
        preferred_username,
        tenant: None,
        domain_owner_verified: false,
    })
}

/// Whether the ID token vouches for the profile's address: the configured
/// `email_verified_claim` when it names another claim than the standard one, which is read from
/// the standard ID token claims; only an explicit `true` is verified.
fn email_verification(
    provider: &ExternalAuthProviderConfig,
    claims: &OidcIdTokenClaims,
) -> EmailVerification {
    let claim = provider
        .email_verified_claim
        .as_deref()
        .unwrap_or("email_verified");
    let verified = if claim.trim() == "email_verified" {
        claims.email_verified() == Some(true)
    } else {
        serde_json::to_value(claims)
            .ok()
            .and_then(|value| extract_claim_bool(&value, claim))
            == Some(true)
    };
    if verified {
        EmailVerification::Verified
    } else {
        EmailVerification::Unverified
    }
}

#[cfg(test)]
#[path = "oidc/profile_tests.rs"]
mod profile_tests;

#[cfg(test)]
#[expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
mod injected_transport_tests {
    use super::*;
    use crate::provider::test_support::{
        INTERRUPTED_RESPONSE, OVERSIZED_RESPONSE, discovery_problem, loopback_provider, serve_once,
    };

    /// A discovery body over the read limit is an invalid response; a body cut short is a
    /// request that did not complete. Both come from the one transport classification.
    #[tokio::test]
    async fn oversized_discovery_is_invalid_and_an_interrupted_one_is_a_request_failure() {
        for (response, expected) in [
            (OVERSIZED_RESPONSE, ProviderProblem::InvalidResponse),
            (INTERRUPTED_RESPONSE, ProviderProblem::Request),
        ] {
            let provider = loopback_provider(serve_once(response).await);
            let error = discover_provider(&provider)
                .await
                .expect_err("discovery fails");
            assert_eq!(discovery_problem(&error), expected, "{error:?}");
        }
    }

    /// A stored callback whose state is missing or malformed fails as stored state before any
    /// request (the issuer is unreachable, so a discovery attempt would fail differently).
    #[tokio::test]
    async fn callback_state_is_checked_as_stored_state_before_discovery() {
        let mut provider = crate::provider::test_support::tests_for_transport_config();
        provider.issuer_url = Some("http://127.0.0.1:1".to_string());
        let callback = |nonce: Option<&str>, redirect_uri: &str| ExternalAuthCallback {
            code: "code".to_string(),
            nonce: nonce.map(str::to_string),
            pkce_verifier: Some("verifier".to_string()),
            redirect_uri: redirect_uri.to_string(),
        };
        for (callback, field) in [
            (callback(Some("nonce"), "not a url"), "redirect_uri"),
            (callback(None, "http://localhost/callback"), "nonce"),
        ] {
            let error = OidcProviderDriver::new()
                .exchange_callback(&provider, callback)
                .await
                .expect_err("the stored state is refused");
            assert!(
                matches!(
                    error,
                    ExternalAuthError::InvalidStored { field: found, .. } if found == field
                ),
                "{error:?}"
            );
        }
    }
    #[test]
    fn invalid_fallback_ua_is_an_initialization_error_and_debug_redacts_credentials() {
        let mut provider = crate::provider::test_support::tests_for_transport_config();
        provider.outbound_http_user_agent = Some("bad\r\nua".into());
        assert!(oidc_http_client(&provider).is_err());
        let debug = format!("{provider:?}");
        assert!(!debug.contains("client-secret"));
        assert!(debug.contains("<redacted>"));
    }

    #[tokio::test]
    async fn oidc_buffered_adapter_keeps_injected_identity_and_response_contract() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/jwks", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 2048];
            let len = socket.read(&mut bytes).await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"keys\":[]}").await.unwrap();
            String::from_utf8_lossy(&bytes[..len]).to_string()
        });
        let mut provider = crate::provider::test_support::tests_for_transport_config();
        provider.outbound_http_client = Some(
            crate::provider::test_support::http_builder()
                .no_proxy()
                .user_agent("OidcProduct/42")
                .build()
                .unwrap(),
        );
        let client = oidc_http_client(&provider).unwrap();
        let request = openidconnect::http::Request::get(url)
            .body(Vec::new())
            .unwrap();
        let response = client.call(request).await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(response.body(), br#"{"keys":[]}"#);
        assert!(server.await.unwrap().contains("OidcProduct/42"));
        #[cfg(feature = "microsoft")]
        assert!(format!("{:?}", client.http()).contains("HttpClient"));
    }

    #[tokio::test]
    async fn injected_transport_preserves_product_ua_and_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 2048];
            let len = socket.read(&mut bytes).await.unwrap();
            socket.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1/forbidden\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            String::from_utf8_lossy(&bytes[..len]).to_string()
        });
        let mut provider = crate::provider::test_support::tests_for_transport_config();
        provider.outbound_http_user_agent = Some("must-not-override-product".into());
        provider.outbound_http_client = Some(
            crate::provider::test_support::http_builder()
                .no_proxy()
                .user_agent("Product/42")
                .build()
                .unwrap(),
        );
        let client = oidc_http_client(&provider).unwrap();
        let response = client.client.get(url).send().await.unwrap();
        assert_eq!(response.status(), 307);
        assert!(server.await.unwrap().contains("Product/42"));
    }

    /// Verify this provider's injection entrypoint retains the product deadline.
    #[tokio::test]
    async fn injected_transport_preserves_product_timeout() {
        let mut provider = crate::provider::test_support::tests_for_transport_config();
        provider.outbound_http_client = Some(
            crate::provider::test_support::http_builder()
                .no_proxy()
                .timeout(std::time::Duration::from_millis(50))
                .build()
                .unwrap(),
        );
        let client = oidc_http_client(&provider).unwrap();
        crate::provider::test_support::assert_injected_timeout(client.client).await;
    }
}
