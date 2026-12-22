//! `OpenID` Connect Authorization Code client with typed ID-token validation.

mod claims;
mod client;
pub(crate) mod discovery;
pub(crate) mod jose;
pub(crate) mod jwks;
mod token;

use crate::oauth2::OAuth2Error;
pub use client::{AuthorizationStart, OidcClient, OidcClientSettings, OidcRuntime};
pub use discovery::ProviderMetadata;
pub use token::{UnverifiedIdToken, VerifiedIdToken, VerifiedUserInfo};

/// The accepted clock skew used by the built-in validation policy.
pub const DEFAULT_CLOCK_SKEW_SECONDS: i64 = 60;
/// The maximum accepted age of an ID token's `iat`.
pub const DEFAULT_MAX_ID_TOKEN_AGE_SECONDS: i64 = 24 * 60 * 60;

/// Issuer comparison policy.
///
/// Generic clients use [`ExactIssuer`]. A provider adapter with a specified multi-tenant issuer
/// rule can implement this trait, but the protocol still verifies the signature before invoking
/// the policy for ID-token claims.
pub trait IssuerPolicy: Send + Sync {
    /// Whether an ID token's signed `actual` issuer is acceptable for `expected`.
    fn accepts_id_token(&self, expected: &str, actual: &str) -> bool;

    /// Whether a Discovery document's `actual` issuer is acceptable for `expected`.
    ///
    /// Defaults to the ID-token rule. A multi-tenant adapter may override this to accept the
    /// provider's discovery issuer template, but that relaxation never applies to signed claims.
    fn accepts_discovery(&self, expected: &str, actual: &str) -> bool {
        self.accepts_id_token(expected, actual)
    }
}

/// Byte-exact issuer matching, with no trimming, case folding or URL normalization.
#[derive(Clone, Copy, Debug, Default)]
pub struct ExactIssuer;

impl IssuerPolicy for ExactIssuer {
    fn accepts_id_token(&self, expected: &str, actual: &str) -> bool {
        expected == actual
    }
}

/// Structured OIDC protocol failures. No variant carries token text, claim values or key bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OidcError {
    /// The client settings or OAuth request values are invalid.
    #[error("invalid OIDC client request: {0}")]
    OAuth(OAuth2Error),
    /// Client scopes contain control characters or exceed the protocol bound.
    #[error("the OIDC scopes are invalid")]
    InvalidScopes,
    /// Discovery or JWKS transport did not complete.
    #[error("OIDC metadata request failed")]
    MetadataRequest,
    /// Discovery or JWKS returned a non-success HTTP status.
    #[error("OIDC metadata returned HTTP {0}")]
    MetadataStatus(u16),
    /// Discovery metadata or JWKS exceeded its protocol size bound.
    #[error("OIDC metadata is too large")]
    MetadataTooLarge,
    /// Discovery metadata or JWKS was not the expected strict JSON document.
    #[error("OIDC metadata is malformed")]
    InvalidMetadata,
    /// The discovered issuer is not accepted by the configured issuer policy.
    #[error("the discovered issuer does not match the configured issuer")]
    DiscoveryIssuerMismatch,
    /// The JWKS request did not complete.
    #[error("the JWKS request failed")]
    JwksRequest,
    /// The JWKS endpoint returned a non-success HTTP status.
    #[error("the JWKS endpoint returned HTTP {0}")]
    JwksStatus(u16),
    /// The JWKS response exceeded its protocol size bound.
    #[error("the JWKS response is too large")]
    JwksTooLarge,
    /// The JWKS response was not the expected strict JSON document.
    #[error("the JWKS response is malformed")]
    InvalidJwks,
    /// A refresh was suppressed by the bounded JWKS refresh policy.
    #[error("the JWKS refresh policy refused another fetch")]
    JwksRefreshThrottled,
    /// `kid` selection had no compatible signing key.
    #[error("no compatible JWKS signing key was found")]
    JwksKeyNotFound,
    /// More than one compatible signing key existed without a unique selector.
    #[error("more than one JWKS signing key matched")]
    JwksAmbiguousKey,
    /// The selected key was malformed or could not implement the token algorithm.
    #[error("the selected JWKS signing key is invalid")]
    JwksInvalidKey,
    /// The ID token was not a bounded compact JWS.
    #[error("the ID token is not a valid compact JWS")]
    MalformedIdToken,
    /// The ID token exceeded the protocol size bound.
    #[error("the ID token is too large")]
    IdTokenTooLarge,
    /// The JWS protected header violated the accepted profile.
    #[error("the JWS protected header is invalid")]
    InvalidJoseHeader,
    /// The JWS algorithm is outside the static allow-list.
    #[error("the JWS algorithm is not supported")]
    UnsupportedAlgorithm,
    /// The verified discovery metadata did not permit the token algorithm.
    #[error("the discovered metadata does not allow the token's JWS algorithm")]
    AlgorithmNotAllowed,
    /// The signature was not in the fixed-width encoding required by the JWS algorithm.
    #[error("the ID token signature has an invalid encoding")]
    InvalidSignatureEncoding,
    /// The ID token signature did not verify.
    #[error("the ID token signature verification failed")]
    InvalidSignature,
    /// The verified payload was not a bounded JSON object.
    #[error("the ID token claims are malformed")]
    MalformedClaims,
    /// A required claim was absent.
    #[error("the ID token has no {0} claim")]
    MissingClaim(&'static str),
    /// A claim had the wrong JSON type, syntax or bound.
    #[error("the ID token {0} claim is invalid")]
    InvalidClaim(&'static str),
    /// The signed `iss` claim did not satisfy the configured issuer policy.
    #[error("the ID token issuer does not match the configured issuer")]
    IssuerMismatch,
    /// The signed `aud` claim did not contain this client.
    #[error("the ID token audience does not contain this client")]
    AudienceMismatch,
    /// The signed `azp` claim was absent or wrong where required.
    #[error("the ID token authorized party is invalid")]
    AuthorizedPartyMismatch,
    /// The ID token's expiry has passed outside the accepted skew.
    #[error("the ID token has expired")]
    Expired,
    /// The ID token was issued too far in the future.
    #[error("the ID token was issued in the future")]
    IssuedInFuture,
    /// The ID token was issued too long ago for a fresh sign-in.
    #[error("the ID token was issued too long ago")]
    IssuedTooLongAgo,
    /// The optional `nbf` claim is later than the accepted skew window.
    #[error("the ID token is not yet valid")]
    NotYetValid,
    /// The signed nonce did not equal the nonce saved for this authorization request.
    #[error("the ID token nonce does not match the authorization request")]
    NonceMismatch,
    /// The optional `at_hash` claim did not match the access token and JWS hash.
    #[error("the ID token access-token hash does not match")]
    AccessTokenHashMismatch,
    /// `at_hash` cannot be checked for the selected JWS algorithm under this policy.
    #[error("at_hash cannot be validated for the selected JWS algorithm")]
    AccessTokenHashUnsupported,
    /// The clock source returned a time before the Unix epoch.
    #[error("the wall clock is before the Unix epoch")]
    ClockBeforeUnixEpoch,
    /// `UserInfo` omitted `sub`.
    #[error("the UserInfo response has no valid subject")]
    InvalidUserInfoSubject,
    /// `UserInfo`'s subject differed from the already verified ID token subject.
    #[error("the UserInfo subject does not match the verified ID token")]
    UserInfoSubjectMismatch,
    /// Discovery metadata did not provide a `UserInfo` endpoint.
    #[error("OIDC metadata has no UserInfo endpoint")]
    MissingUserInfoEndpoint,
    /// The `UserInfo` request did not complete.
    #[error("the UserInfo request failed")]
    UserInfoRequest,
    /// The `UserInfo` endpoint returned a status other than HTTP 200.
    #[error("the UserInfo endpoint returned HTTP {0}")]
    UserInfoStatus(u16),
    /// The `UserInfo` response exceeded its protocol size bound.
    #[error("the UserInfo response is too large")]
    UserInfoTooLarge,
    /// The `UserInfo` response was not a strict bounded JSON object.
    #[error("the UserInfo response is malformed")]
    InvalidUserInfo,
    /// A `UserInfo` claim had the wrong type, syntax or bound.
    #[error("the UserInfo {0} claim is invalid")]
    InvalidUserInfoClaim(&'static str),
}

impl From<OAuth2Error> for OidcError {
    fn from(error: OAuth2Error) -> Self {
        Self::OAuth(error)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod userinfo_tests;

pub(crate) struct Clock<'a> {
    source: &'a dyn aster_forge_utils::time::TimeSource,
}

impl<'a> Clock<'a> {
    pub(crate) const fn new(source: &'a dyn aster_forge_utils::time::TimeSource) -> Self {
        Self { source }
    }

    pub(crate) fn unix_seconds(self) -> Result<i64, OidcError> {
        #[expect(
            clippy::disallowed_methods,
            reason = "exemption 6 of #404: OAuth/OIDC claims have no database lock and this crate cannot depend on aster_forge_db"
        )]
        let now = self.source.now();
        let seconds = now.timestamp();
        if seconds < 0 {
            return Err(OidcError::ClockBeforeUnixEpoch);
        }
        Ok(seconds)
    }
}
