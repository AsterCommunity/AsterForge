#![expect(
    clippy::map_err_ignore,
    reason = "request validation and randomness deliberately collapse library errors to fixed protocol causes"
)]

//! OAuth 2.0 Authorization Code client mechanics.
//!
//! This module owns request construction, PKCE S256, state/nonce randomness and the three client
//! authentication forms. Provider transport policy, error classification and profile mapping stay
//! with the caller.

use base64::Engine as _;
use std::fmt;
use url::Url;

const TOKEN_MAX_BYTES: usize = 64 * 1024;
const OAUTH_TEXT_MAX_BYTES: usize = 2048;
const ID_TOKEN_MAX_BYTES: usize = 64 * 1024;
const RANDOM_BYTES: usize = 32;

/// How a client authenticates at the token endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientAuthenticationMethod {
    /// HTTP Basic with RFC 6749 form-urlencoded client credentials.
    ClientSecretBasic,
    /// `client_id` and `client_secret` in the form body.
    ClientSecretPost,
    /// A public client with no secret; only `client_id` is sent.
    PublicClient,
}

/// OAuth 2.0 client identity and one fixed authentication method.
#[derive(Clone)]
pub struct OAuth2Client {
    client_id: String,
    client_secret: Option<String>,
    method: ClientAuthenticationMethod,
}

impl OAuth2Client {
    /// Creates a client with exactly one explicit authentication method.
    ///
    /// # Errors
    ///
    /// Refuses an empty/control-bearing client ID, a missing secret for a confidential method, or
    /// a secret supplied to [`ClientAuthenticationMethod::PublicClient`].
    pub fn new(
        client_id: impl Into<String>,
        client_secret: Option<String>,
        method: ClientAuthenticationMethod,
    ) -> Result<Self, OAuth2Error> {
        let client_id = client_id.into();
        validate_oauth_text(&client_id, "client_id")?;
        match (method, client_secret.as_deref()) {
            (ClientAuthenticationMethod::PublicClient, Some(_)) => {
                return Err(OAuth2Error::SecretWithPublicClient);
            }
            (
                ClientAuthenticationMethod::ClientSecretBasic
                | ClientAuthenticationMethod::ClientSecretPost,
                None,
            ) => return Err(OAuth2Error::MissingClientSecret),
            (_, Some(secret)) => validate_secret(secret)?,
            (_, None) => {}
        }
        Ok(Self {
            client_id,
            client_secret,
            method,
        })
    }

    /// The fixed authentication method.
    #[must_use]
    pub const fn authentication_method(&self) -> ClientAuthenticationMethod {
        self.method
    }

    /// The validated client ID. It is public protocol data, not a credential.
    #[must_use]
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Builds an Authorization Code URL with state, PKCE S256 and optional OIDC nonce.
    ///
    /// # Errors
    ///
    /// Refuses malformed or non-HTTP(S) endpoints and malformed redirect URIs.
    pub fn authorization_url(
        &self,
        endpoint: &str,
        redirect_uri: &str,
        scopes: &str,
        request: &AuthorizationRequest,
    ) -> Result<String, OAuth2Error> {
        let mut url = parse_endpoint(endpoint)?;
        validate_redirect_uri(redirect_uri)?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("response_type", "code");
            query.append_pair("client_id", &self.client_id);
            query.append_pair("redirect_uri", redirect_uri);
            if !scopes.trim().is_empty() {
                query.append_pair("scope", scopes.trim());
            }
            query.append_pair("state", &request.state);
            query.append_pair("code_challenge", &request.code_challenge);
            query.append_pair("code_challenge_method", "S256");
            if let Some(nonce) = request.nonce() {
                query.append_pair("nonce", nonce);
            }
        }
        Ok(url.into())
    }

    /// Builds one Authorization Code token request without sending or retrying it.
    ///
    /// # Errors
    ///
    /// Refuses an invalid token endpoint, missing code/redirect/PKCE verifier, or an unsupported
    /// PKCE verifier shape.
    pub fn token_request(
        &self,
        endpoint: &str,
        code: &str,
        redirect_uri: &str,
        pkce_verifier: &str,
    ) -> Result<TokenRequest, OAuth2Error> {
        validate_oauth_text(code, "code")?;
        validate_redirect_uri(redirect_uri)?;
        validate_pkce_verifier(pkce_verifier)?;
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.append_pair("grant_type", "authorization_code");
        form.append_pair("code", code);
        form.append_pair("redirect_uri", redirect_uri);
        form.append_pair("code_verifier", pkce_verifier);

        let authorization = match self.method {
            ClientAuthenticationMethod::ClientSecretBasic => {
                let secret = self
                    .client_secret
                    .as_deref()
                    .ok_or(OAuth2Error::MissingClientSecret)?;
                let encoded_id = encode_basic_component(&self.client_id);
                let encoded_secret = encode_basic_component(secret);
                let credentials = format!("{encoded_id}:{encoded_secret}");
                Some(format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(credentials)
                ))
            }
            ClientAuthenticationMethod::ClientSecretPost => {
                let secret = self
                    .client_secret
                    .as_deref()
                    .ok_or(OAuth2Error::MissingClientSecret)?;
                form.append_pair("client_id", &self.client_id);
                form.append_pair("client_secret", secret);
                None
            }
            ClientAuthenticationMethod::PublicClient => {
                form.append_pair("client_id", &self.client_id);
                None
            }
        };
        Ok(TokenRequest {
            url: parse_endpoint(endpoint)?.into(),
            form: form.finish(),
            authorization,
        })
    }
}

impl fmt::Debug for OAuth2Client {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuth2Client")
            .field("client_id", &self.client_id)
            .field("has_client_secret", &self.client_secret.is_some())
            .field("method", &self.method)
            .finish()
    }
}

/// Fresh state, PKCE verifier/challenge and, when requested, OIDC nonce.
#[derive(Clone)]
pub struct AuthorizationRequest {
    state: String,
    nonce: Option<String>,
    pkce_verifier: String,
    code_challenge: String,
}

impl AuthorizationRequest {
    /// Generates state and PKCE material from 256 bits of operating-system randomness each.
    ///
    /// # Errors
    ///
    /// Returns [`OAuth2Error::RandomGenerationFailed`] if the system CSPRNG fails, or a PKCE
    /// construction error that is not reachable for freshly generated verifiers.
    pub fn generate() -> Result<Self, OAuth2Error> {
        Self::generate_core(None)
    }

    /// Generates state, nonce and PKCE material for an OIDC authorization request.
    ///
    /// # Errors
    ///
    /// Returns [`OAuth2Error::RandomGenerationFailed`] if the system CSPRNG fails.
    pub fn generate_with_nonce() -> Result<Self, OAuth2Error> {
        Self::generate_core(Some(random_token()?))
    }

    fn generate_core(nonce: Option<String>) -> Result<Self, OAuth2Error> {
        let state = random_token()?;
        let pkce_verifier = random_token()?;
        let code_challenge = pkce_s256(&pkce_verifier)?;
        Ok(Self {
            state,
            nonce,
            pkce_verifier,
            code_challenge,
        })
    }

    /// Opaque CSRF state persisted by the caller and checked once on callback.
    #[must_use]
    pub fn state(&self) -> &str {
        &self.state
    }

    /// Opaque OIDC nonce associated with this authorization request.
    #[must_use]
    pub fn nonce(&self) -> Option<&str> {
        self.nonce.as_deref()
    }

    /// PKCE verifier persisted by the caller and sent only to the token endpoint.
    #[must_use]
    pub fn pkce_verifier(&self) -> &str {
        &self.pkce_verifier
    }
}

impl fmt::Debug for AuthorizationRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthorizationRequest")
            .field("state", &"<redacted>")
            .field("nonce", &self.nonce.as_ref().map(|_| "<redacted>"))
            .field("pkce_verifier", &"<redacted>")
            .field("code_challenge", &self.code_challenge)
            .finish()
    }
}

/// One encoded token-endpoint request. `Debug` and `Display` never expose credentials or the code.
#[derive(Clone)]
pub struct TokenRequest {
    url: String,
    form: String,
    authorization: Option<String>,
}

impl TokenRequest {
    /// The validated token endpoint.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The `application/x-www-form-urlencoded` request body.
    #[must_use]
    pub fn form_body(&self) -> &str {
        &self.form
    }

    /// The Basic `Authorization` header value for `client_secret_basic`; never present for post or
    /// public clients.
    #[must_use]
    pub fn authorization_header(&self) -> Option<&str> {
        self.authorization.as_deref()
    }
}

impl fmt::Debug for TokenRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenRequest")
            .field("url", &redacted_endpoint(&self.url))
            .field("form", &"<redacted>")
            .field("has_authorization", &self.authorization.is_some())
            .finish()
    }
}

/// Success fields from a token response. Secrets and tokens are absent from `Debug`.
#[derive(Clone)]
pub struct TokenResponse {
    access_token: String,
    token_type: Option<String>,
    id_token: Option<String>,
    expires_in: Option<u64>,
}

impl TokenResponse {
    /// Parses and type-checks a successful token endpoint body.
    ///
    /// # Errors
    ///
    /// Refuses malformed/duplicate JSON, missing or empty access tokens, non-Bearer token types,
    /// and fields of the wrong type.
    pub fn parse(body: &[u8]) -> Result<Self, OAuth2Error> {
        if body.len() > TOKEN_MAX_BYTES {
            return Err(OAuth2Error::TokenResponseTooLarge);
        }
        let value = crate::json::parse(body, 16).ok_or(OAuth2Error::InvalidTokenResponse)?;
        let object = value.as_object().ok_or(OAuth2Error::InvalidTokenResponse)?;
        let access_token = required_string(object, "access_token")?.to_owned();
        if access_token.trim().is_empty() {
            return Err(OAuth2Error::MissingAccessToken);
        }
        if access_token.len() > ID_TOKEN_MAX_BYTES {
            return Err(OAuth2Error::InvalidTokenResponse);
        }
        let token_type = optional_string(object, "token_type")?.map(str::to_owned);
        if token_type
            .as_deref()
            .is_some_and(|value| !value.eq_ignore_ascii_case("bearer"))
        {
            return Err(OAuth2Error::UnsupportedTokenType);
        }
        let id_token = optional_string(object, "id_token")?
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if id_token
            .as_ref()
            .is_some_and(|value| value.len() > TOKEN_MAX_BYTES)
        {
            return Err(OAuth2Error::InvalidTokenResponse);
        }
        let expires_in = match object.get("expires_in") {
            None => None,
            Some(value) => Some(value.as_u64().ok_or(OAuth2Error::InvalidTokenResponse)?),
        };
        Ok(Self {
            access_token,
            token_type,
            id_token,
            expires_in,
        })
    }

    /// The opaque access token. Never log it.
    #[must_use]
    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    /// The compact ID token when supplied. Still unverified.
    #[must_use]
    pub fn id_token(&self) -> Option<&str> {
        self.id_token.as_deref()
    }

    /// The accepted Bearer token type, when present.
    #[must_use]
    pub fn token_type(&self) -> Option<&str> {
        self.token_type.as_deref()
    }

    /// Lifetime in seconds advertised by the token endpoint.
    #[must_use]
    pub const fn expires_in(&self) -> Option<u64> {
        self.expires_in
    }
}

impl fmt::Debug for TokenResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenResponse")
            .field("access_token", &"<redacted>")
            .field("token_type", &self.token_type)
            .field("has_id_token", &self.id_token.is_some())
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// Computes the RFC 7636 S256 PKCE challenge.
///
/// # Errors
///
/// Refuses verifiers outside the RFC 7636 syntax.
pub fn pkce_s256(verifier: &str) -> Result<String, OAuth2Error> {
    validate_pkce_verifier(verifier)?;
    let mut hasher = aster_forge_crypto::Sha256Hasher::new();
    hasher.update(verifier.as_bytes());
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hasher.finalize()))
}

/// Fixed OAuth/OIDC client-construction and token-response failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OAuth2Error {
    /// The client ID is absent or malformed.
    #[error("invalid OAuth client ID")]
    InvalidClientId,
    /// A confidential client method was selected without a secret.
    #[error("the selected client authentication method requires a secret")]
    MissingClientSecret,
    /// A public client was configured with a secret.
    #[error("a public client cannot carry a client secret")]
    SecretWithPublicClient,
    /// The secret contains forbidden control characters or exceeds the bound.
    #[error("invalid OAuth client secret")]
    InvalidClientSecret,
    /// An endpoint is not an absolute HTTP(S) URL without a fragment.
    #[error("invalid OAuth endpoint")]
    InvalidEndpoint,
    /// The redirect URI is not an absolute URL accepted by the client.
    #[error("invalid OAuth redirect URI")]
    InvalidRedirectUri,
    /// The authorization code is empty or malformed.
    #[error("invalid authorization code")]
    InvalidCode,
    /// An OIDC nonce was requested but none was generated.
    #[error("the authorization request has no nonce")]
    MissingNonce,
    /// The PKCE verifier is outside RFC 7636's 43..128 unreserved-character syntax.
    #[error("invalid PKCE verifier")]
    InvalidPkceVerifier,
    /// The operating-system CSPRNG could not supply randomness.
    #[error("system random generation failed")]
    RandomGenerationFailed,
    /// The token response body exceeded the protocol bound.
    #[error("the token response is too large")]
    TokenResponseTooLarge,
    /// The token response is not a valid success document.
    #[error("the token response is malformed")]
    InvalidTokenResponse,
    /// The response omitted `access_token` or supplied only whitespace.
    #[error("the token response has no access token")]
    MissingAccessToken,
    /// The response advertises a token type other than Bearer.
    #[error("the token type is not Bearer")]
    UnsupportedTokenType,
}

fn random_token() -> Result<String, OAuth2Error> {
    let mut bytes = [0_u8; RANDOM_BYTES];
    aster_forge_crypto::fill_random(&mut bytes).map_err(|_| OAuth2Error::RandomGenerationFailed)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn encode_basic_component(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn validate_oauth_text(value: &str, field: &'static str) -> Result<(), OAuth2Error> {
    if value.is_empty() || value.len() > OAUTH_TEXT_MAX_BYTES || value.chars().any(char::is_control)
    {
        return Err(match field {
            "client_id" => OAuth2Error::InvalidClientId,
            "code" => OAuth2Error::InvalidCode,
            _ => OAuth2Error::InvalidEndpoint,
        });
    }
    Ok(())
}

fn validate_secret(secret: &str) -> Result<(), OAuth2Error> {
    if secret.is_empty() || secret.len() > 64 * 1024 || secret.chars().any(char::is_control) {
        return Err(OAuth2Error::InvalidClientSecret);
    }
    Ok(())
}

fn validate_pkce_verifier(verifier: &str) -> Result<(), OAuth2Error> {
    let bytes = verifier.as_bytes();
    if !(43..=128).contains(&bytes.len())
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'))
    {
        return Err(OAuth2Error::InvalidPkceVerifier);
    }
    Ok(())
}

fn validate_redirect_uri(value: &str) -> Result<(), OAuth2Error> {
    let parsed = Url::parse(value).map_err(|_| OAuth2Error::InvalidRedirectUri)?;
    if parsed.scheme().is_empty() || parsed.fragment().is_some() {
        return Err(OAuth2Error::InvalidRedirectUri);
    }
    Ok(())
}

fn parse_endpoint(value: &str) -> Result<Url, OAuth2Error> {
    let parsed = Url::parse(value).map_err(|_| OAuth2Error::InvalidEndpoint)?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(OAuth2Error::InvalidEndpoint);
    }
    Ok(parsed)
}

fn redacted_endpoint(value: &str) -> String {
    Url::parse(value).map_or_else(
        |_| "<invalid>".to_owned(),
        |mut parsed| {
            parsed.set_query(None);
            parsed.to_string()
        },
    )
}

fn required_string<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    field: &'static str,
) -> Result<&'a str, OAuth2Error> {
    let value = object
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(OAuth2Error::InvalidTokenResponse)?;
    Ok(value)
}

fn optional_string<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> Result<Option<&'a str>, OAuth2Error> {
    match object.get(field) {
        None => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(OAuth2Error::InvalidTokenResponse),
    }
}

#[cfg(test)]
mod tests;
