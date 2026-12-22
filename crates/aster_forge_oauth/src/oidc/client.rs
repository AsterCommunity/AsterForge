//! Stateful OIDC client facade with injectable wall-clock and bounded JWKS state.

use super::discovery::{self, ProviderMetadata};
use super::jwks::{JwksCacheKey, JwksStore};
use super::token::{
    USERINFO_MAX_BYTES, UnverifiedIdToken, VerifiedIdToken, VerifiedUserInfo,
    validate_userinfo_subject,
};
use super::{Clock, ExactIssuer, IssuerPolicy, OidcError};
use crate::oauth2::{self, ClientAuthenticationMethod, OAuth2Client, TokenRequest};
use aster_forge_http::{HttpClient, ResponseBodyError, read_reqwest_body_limited};
use aster_forge_utils::time::TimeSource;
use std::fmt;
use std::sync::Arc;

/// Runtime state shared by clients for the same provider process.
///
/// It owns the injectable token-validation clock and bounded JWKS caches. It contains no global
/// static state and no database dependency.
pub struct OidcRuntime {
    time_source: Arc<dyn TimeSource>,
    jwks: JwksStore,
}

impl OidcRuntime {
    /// Creates runtime state over the product's configured time source.
    #[must_use]
    pub fn new(time_source: Arc<dyn TimeSource>) -> Self {
        Self {
            time_source,
            jwks: JwksStore::new(),
        }
    }

    fn clock(&self) -> Clock<'_> {
        Clock::new(self.time_source.as_ref())
    }
}

/// OIDC client settings assembled by a provider adapter.
#[derive(Clone)]
pub struct OidcClientSettings {
    /// Exact issuer configured for this provider.
    pub issuer: String,
    /// OAuth/OIDC client ID.
    pub client_id: String,
    /// Optional client secret. Never shown by `Debug`.
    pub client_secret: Option<String>,
    /// One explicit token-endpoint authentication method.
    pub authentication_method: ClientAuthenticationMethod,
    /// Space-separated scopes for the authorization request.
    pub scopes: String,
}

impl fmt::Debug for OidcClientSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OidcClientSettings")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("authentication_method", &self.authentication_method)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Validated OIDC client bound to transport, clock, issuer policy and JWKS runtime.
pub struct OidcClient {
    expected_issuer: String,
    oauth2: OAuth2Client,
    scopes: String,
    http: HttpClient,
    runtime: Arc<OidcRuntime>,
    issuer_policy: Arc<dyn IssuerPolicy>,
}

impl OidcClient {
    /// Builds a client. Network I/O starts only when a method is called.
    ///
    /// # Errors
    ///
    /// Refuses an invalid issuer, control-bearing scopes, or an inconsistent client secret and
    /// client-authentication method.
    pub fn new(
        settings: OidcClientSettings,
        http: HttpClient,
        runtime: Arc<OidcRuntime>,
        issuer_policy: Arc<dyn IssuerPolicy>,
    ) -> Result<Self, OidcError> {
        discovery::validate_issuer_url(&settings.issuer)?;
        if settings.scopes.len() > 4096 || settings.scopes.chars().any(char::is_control) {
            return Err(OidcError::InvalidScopes);
        }
        let oauth2 = OAuth2Client::new(
            settings.client_id,
            settings.client_secret,
            settings.authentication_method,
        )?;
        Ok(Self {
            expected_issuer: settings.issuer,
            oauth2,
            scopes: settings.scopes,
            http,
            runtime,
            issuer_policy,
        })
    }

    /// Builds a generic client with byte-exact issuer matching.
    ///
    /// # Errors
    ///
    /// Refuses invalid settings exactly as [`Self::new`].
    pub fn exact(
        settings: OidcClientSettings,
        http: HttpClient,
        runtime: Arc<OidcRuntime>,
    ) -> Result<Self, OidcError> {
        Self::new(settings, http, runtime, Arc::new(ExactIssuer))
    }

    /// Fetches and validates `OpenID` Provider Discovery metadata.
    ///
    /// # Errors
    ///
    /// Returns structured transport, status, size, syntax or issuer failures.
    pub async fn discover(&self) -> Result<ProviderMetadata, OidcError> {
        discovery::discover(
            &self.expected_issuer,
            self.issuer_policy.as_ref(),
            &self.http,
        )
        .await
    }

    /// Creates state, nonce and PKCE material plus the exact authorization URL.
    ///
    /// # Errors
    ///
    /// Refuses invalid redirect/endpoints or a failure of the operating-system CSPRNG.
    pub fn start_authorization(
        &self,
        metadata: &ProviderMetadata,
        redirect_uri: &str,
    ) -> Result<AuthorizationStart, OidcError> {
        self.require_bound_metadata(metadata)?;
        let request = oauth2::AuthorizationRequest::generate_with_nonce()?;
        let authorization_url = self.oauth2.authorization_url(
            metadata.authorization_endpoint(),
            redirect_uri,
            &self.scopes,
            &request,
        )?;
        Ok(AuthorizationStart {
            authorization_url,
            state: request.state().to_owned(),
            nonce: request
                .nonce()
                .ok_or(OidcError::OAuth(oauth2::OAuth2Error::MissingNonce))?
                .to_owned(),
            pkce_verifier: request.pkce_verifier().to_owned(),
        })
    }

    /// Builds the token request for this client and metadata.
    ///
    /// # Errors
    ///
    /// Returns the protocol validation failure for the code, redirect URI or PKCE verifier.
    pub fn token_request(
        &self,
        metadata: &ProviderMetadata,
        code: &str,
        redirect_uri: &str,
        pkce_verifier: &str,
    ) -> Result<TokenRequest, OidcError> {
        self.require_bound_metadata(metadata)?;
        Ok(self.oauth2.token_request(
            metadata.token_endpoint(),
            code,
            redirect_uri,
            pkce_verifier,
        )?)
    }

    /// Verifies the compact ID token and every mandatory claim before returning a verified value.
    ///
    /// Signature verification happens before payload decoding, and the cache refresh path is
    /// bounded to one rotation fetch per authorization.
    ///
    /// # Errors
    ///
    /// Returns a structured header, key, signature, claim, time, nonce or `at_hash` failure.
    pub async fn validate_id_token(
        &self,
        metadata: &ProviderMetadata,
        compact_id_token: &str,
        access_token: &str,
        expected_nonce: &str,
    ) -> Result<VerifiedIdToken, OidcError> {
        self.require_bound_metadata(metadata)?;
        let token = UnverifiedIdToken::parse(compact_id_token)?;
        let algorithm = token.parsed.header.algorithm;
        if !metadata.allows_algorithm(algorithm) {
            return Err(OidcError::AlgorithmNotAllowed);
        }
        let verifier = self
            .runtime
            .jwks
            .verifier(
                JwksCacheKey::new(
                    &self.expected_issuer,
                    metadata.issuer(),
                    self.oauth2_client_id(),
                    metadata.jwks_uri(),
                ),
                &self.http,
                algorithm,
                token.key_id(),
            )
            .await?;
        let verified_payload = token.verify(&verifier)?;
        let now = self.runtime.clock().unix_seconds()?;
        VerifiedIdToken::from_verified_payload(
            &verified_payload,
            &self.expected_issuer,
            self.issuer_policy.as_ref(),
            self.oauth2_client_id(),
            expected_nonce,
            access_token,
            now,
            super::DEFAULT_CLOCK_SKEW_SECONDS,
        )
    }

    /// Fetches `UserInfo` with `access_token` and accepts it only after its subject matches `verified`.
    ///
    /// Redirects are disabled by the injected [`HttpClient`]. The response has a strict status,
    /// media-type, size, JSON and claim shape before a [`VerifiedUserInfo`] is created.
    ///
    /// # Errors
    ///
    /// Returns a structured metadata, transport, status, size, JSON, subject or claim failure. No
    /// error carries the access token or response body.
    pub async fn fetch_userinfo(
        &self,
        metadata: &ProviderMetadata,
        verified: &VerifiedIdToken,
        access_token: &str,
    ) -> Result<VerifiedUserInfo, OidcError> {
        self.require_bound_metadata(metadata)?;
        let endpoint = metadata
            .userinfo_endpoint()
            .ok_or(OidcError::MissingUserInfoEndpoint)?;
        let response = self
            .http
            .get(endpoint)
            .bearer_auth(access_token)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|_error| OidcError::UserInfoRequest)?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(OidcError::UserInfoStatus(status));
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok());
        if !is_json_content_type(content_type) {
            return Err(OidcError::InvalidUserInfo);
        }
        let body = read_reqwest_body_limited(response, USERINFO_MAX_BYTES)
            .await
            .map_err(|error| match error {
                ResponseBodyError::TooLarge { .. } => OidcError::UserInfoTooLarge,
                ResponseBodyError::Read(_) => OidcError::UserInfoRequest,
            })?;
        VerifiedUserInfo::from_payload(&body, verified)
    }

    /// Checks that a non-empty `UserInfo` `sub` exactly equals the signed ID-token subject.
    ///
    /// # Errors
    ///
    /// Refuses a missing/malformed subject and any byte-level mismatch.
    pub fn validate_userinfo_subject(
        &self,
        verified: &VerifiedIdToken,
        userinfo_subject: Option<&str>,
    ) -> Result<(), OidcError> {
        validate_userinfo_subject(verified, userinfo_subject).map(|_| ())
    }

    /// Ensures JWKS metadata is loadable and returns the number of raw keys advertised.
    ///
    /// # Errors
    ///
    /// Returns a structured transport, status, size, syntax or refresh-policy failure.
    pub async fn jwks_key_count(&self, metadata: &ProviderMetadata) -> Result<usize, OidcError> {
        self.require_bound_metadata(metadata)?;
        self.runtime
            .jwks
            .key_count(
                JwksCacheKey::new(
                    &self.expected_issuer,
                    metadata.issuer(),
                    self.oauth2_client_id(),
                    metadata.jwks_uri(),
                ),
                &self.http,
            )
            .await
    }

    fn oauth2_client_id(&self) -> &str {
        self.oauth2.client_id()
    }

    fn require_bound_metadata(&self, metadata: &ProviderMetadata) -> Result<(), OidcError> {
        if metadata.is_bound_to(&self.expected_issuer) {
            Ok(())
        } else {
            Err(OidcError::DiscoveryIssuerMismatch)
        }
    }
}

fn is_json_content_type(value: Option<&str>) -> bool {
    value
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case("application/json"))
}

/// Fresh values that the product stores and binds to one callback.
#[derive(Clone)]
pub struct AuthorizationStart {
    authorization_url: String,
    state: String,
    nonce: String,
    pkce_verifier: String,
}

impl AuthorizationStart {
    /// Provider authorization URL including state, nonce and PKCE S256 challenge.
    #[must_use]
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    /// Opaque one-time CSRF state.
    #[must_use]
    pub fn state(&self) -> &str {
        &self.state
    }

    /// OIDC nonce required on the returned ID token.
    #[must_use]
    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    /// PKCE verifier sent only to the token endpoint.
    #[must_use]
    pub fn pkce_verifier(&self) -> &str {
        &self.pkce_verifier
    }
}

impl fmt::Debug for AuthorizationStart {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthorizationStart")
            .field("authorization_url", &"<redacted>")
            .field("state", &"<redacted>")
            .field("nonce", &"<redacted>")
            .field("pkce_verifier", &"<redacted>")
            .finish()
    }
}
