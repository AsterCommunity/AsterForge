//! Strict local-session JWT issuance and verification over compact HMAC JWS.

use crate::shared::time::unix_seconds;
use crate::tokens::IdSource;
use crate::tokens::{JwtLeeway, TokenBytes, TokenLifetime};
use crate::{AccountPublicId, AuthError, RefreshJti, Result, SessionId, SessionVersion};
use aster_forge_crypto::hmac_sign;
use aster_forge_crypto::{HmacAlgorithm, hmac_verify};
use aster_forge_utils::time::TimeSource;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::{fmt, sync::Arc};

/// Local session credential purpose; OAuth access and OIDC ID tokens use other contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthTokenType {
    /// Short-lived request credential.
    Access,
    /// Single-use server-side session rotation credential.
    Refresh,
}

/// Authentication restriction. Products decide which operations a restricted session may perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Restriction {
    /// Normal login.
    None,
    /// Only product-approved password-change operations are permitted.
    MustChangePassword,
    /// Only reviewing what keeps access to the account, and signing out, are permitted.
    ReviewAccess,
}

/// Required local web-session claims. No product entities or permissions are embedded. Claims are
/// signed, not encrypted, and must never carry secrets. Forge is the only issuer and writes
/// exactly these claims, so a token carrying any other claim is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenClaims {
    /// The account's public id; never the internal [`AccountId`](crate::AccountId). A token whose
    /// `sub` is not a canonical UUID v4 (an integer id, say) fails verification.
    pub sub: AccountPublicId,
    /// Server-side session identity, shared by access and refresh credentials.
    pub sid: SessionId,
    /// Account-wide generation fence checked against current product state.
    pub session_version: SessionVersion,
    /// Credential purpose; verification always requires an expected purpose.
    pub token_type: AuthTokenType,
    /// Single-use refresh identity. Access credentials must omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jti: Option<RefreshJti>,
    /// Explicit login restriction interpreted by product authorization.
    pub restriction: Restriction,
    /// Nonnegative Unix issuance timestamp in seconds.
    pub iat: i64,
    /// Exclusive Unix expiry timestamp, strictly after issuance.
    pub exp: i64,
    /// Optional inclusive not-before time, strictly before expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nbf: Option<i64>,
    /// Required product signing-domain issuer.
    pub iss: String,
    /// Required local-session audience.
    pub aud: String,
}

/// Signature/policy-verified claims. Private construction prevents labeling unchecked JSON as
/// verified. Current account, session, and permissions still require product checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedToken(TokenClaims);
impl VerifiedToken {
    /// Borrows verified claims without exposing the original credential.
    #[must_use]
    pub const fn claims(&self) -> &TokenClaims {
        &self.0
    }
    /// Transfers claims to a product adapter.
    #[must_use]
    pub fn into_claims(self) -> TokenClaims {
        self.0
    }
}

/// Supported HMAC algorithms; headers cannot select a different key family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JwtAlgorithm {
    /// HMAC-SHA-256, at least 32 key bytes.
    Hs256,
    /// HMAC-SHA-384, at least 48 key bytes.
    Hs384,
    /// HMAC-SHA-512, at least 64 key bytes.
    Hs512,
}
impl JwtAlgorithm {
    /// Minimum HMAC key length in bytes. Length alone does not establish entropy.
    #[must_use]
    pub const fn minimum_key_bytes(self) -> usize {
        match self {
            Self::Hs256 => 32,
            Self::Hs384 => 48,
            Self::Hs512 => 64,
        }
    }
}

/// HMAC key wrapper. Products own entropy, loading, rotation, and isolation from AEAD keys.
#[derive(Clone)]
pub struct JwtKey(Arc<[u8]>);
impl JwtKey {
    /// Creates a key with the minimum HS256 size.
    ///
    /// # Errors
    /// Returns `KeyTooShort` for fewer than 32 bytes; this check cannot prove entropy.
    pub fn hmac(secret: impl AsRef<[u8]>) -> Result<Self> {
        let secret = secret.as_ref();
        if secret.len() < JwtAlgorithm::Hs256.minimum_key_bytes() {
            return Err(AuthError::KeyTooShort);
        }
        Ok(Self(Arc::from(secret)))
    }
    fn check(&self, algorithm: JwtAlgorithm) -> Result<()> {
        if self.0.len() < algorithm.minimum_key_bytes() {
            return Err(AuthError::KeyTooShort);
        }
        Ok(())
    }
}
impl fmt::Debug for JwtKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JwtKey(<redacted>)")
    }
}

/// The namespace, algorithm and size budget every token of a product shares, for its
/// [`JwtVerifier`] and the session store's signing (feature `accounts`). Namespace and session checks cannot
/// be disabled; old JWT formats require reauthentication rather than an implicit fallback parser.
/// Lifetimes are not part of it: the signer takes them per issuance ([`TokenLifetimes`]), and
/// verification reads only the token's own `exp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwtDomain {
    issuer: String,
    audience: String,
    algorithm: JwtAlgorithm,
    max_token_bytes: TokenBytes,
}
impl JwtDomain {
    /// The default size budget: 16 KiB.
    pub const DEFAULT_MAX_TOKEN_BYTES: TokenBytes = TokenBytes::new::<{ 16 * 1024 }>();

    /// A domain of `issuer` and `audience`, signed with HS256, with the default size budget.
    ///
    /// # Errors
    /// Returns `InvalidPolicy` for an empty, over-long (256 bytes) or control-character
    /// issuer or audience.
    pub fn new(issuer: impl Into<String>, audience: impl Into<String>) -> Result<Self> {
        let issuer = issuer.into();
        let audience = audience.into();
        crate::shared::validate_identifier(&issuer)?;
        crate::shared::validate_identifier(&audience)?;
        Ok(Self {
            issuer,
            audience,
            algorithm: JwtAlgorithm::Hs256,
            max_token_bytes: Self::DEFAULT_MAX_TOKEN_BYTES,
        })
    }
    /// Selects the sole accepted algorithm with its corresponding minimum key size.
    #[must_use]
    pub const fn with_algorithm(mut self, algorithm: JwtAlgorithm) -> Self {
        self.algorithm = algorithm;
        self
    }
    /// Sets the size budget: a signer refuses to issue a longer token, and a verifier refuses
    /// one before parsing its header.
    #[must_use]
    pub const fn with_max_token_bytes(mut self, bytes: TokenBytes) -> Self {
        self.max_token_bytes = bytes;
        self
    }
    /// Returns the issuer.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }
    /// Returns the audience.
    #[must_use]
    pub fn audience(&self) -> &str {
        &self.audience
    }
    /// Returns the algorithm.
    #[must_use]
    pub const fn algorithm(&self) -> JwtAlgorithm {
        self.algorithm
    }
    /// Returns the size budget.
    #[must_use]
    pub const fn max_token_bytes(&self) -> TokenBytes {
        self.max_token_bytes
    }
    fn exceeds_budget(&self, token: &str) -> bool {
        token.len() > self.max_token_bytes.get::<usize>()
    }
}

/// The lifetimes of one issued pair, chosen per issuance (a product reads them from its live
/// configuration). Named fields keep the two same-typed values from being swapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenLifetimes {
    /// The access token's lifetime.
    pub access: TokenLifetime,
    /// The refresh token's lifetime, which is also the session expiry the store records.
    pub refresh: TokenLifetime,
}

/// Candidate credentials; commit their refresh identity before releasing token strings.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthTokenPair {
    /// Access credential; never log it.
    pub access_token: String,
    /// Refresh credential; never log it.
    pub refresh_token: String,
    /// Refresh identity to commit into the store.
    pub refresh_jti: RefreshJti,
    /// Exclusive access expiry.
    pub access_expires_at: i64,
    /// Exclusive refresh expiry.
    pub refresh_expires_at: i64,
}
impl fmt::Debug for AuthTokenPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthTokenPair")
            .field("access_expires_at", &self.access_expires_at)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .finish_non_exhaustive()
    }
}

/// The claims of one access and refresh pair, as a session row fixes them: signing the same
/// claims again gives the same pair (the refresh grace window).
#[derive(Clone, Debug)]
pub(crate) struct PairClaims {
    /// The account's public id.
    pub(crate) subject: AccountPublicId,
    /// The session.
    pub(crate) session: SessionId,
    /// The account's session version the session was issued at.
    pub(crate) version: SessionVersion,
    /// The session's restriction.
    pub(crate) restriction: Restriction,
    /// The refresh token's id.
    pub(crate) refresh_jti: RefreshJti,
    /// Issue time, Unix seconds.
    pub(crate) issued_at: i64,
    /// Exclusive access expiry, Unix seconds.
    pub(crate) access_expires_at: i64,
    /// Exclusive refresh expiry, Unix seconds.
    pub(crate) refresh_expires_at: i64,
}

/// The signer of session tokens (feature `accounts`), crate-private: only the session store
/// (`sessions::Sessions`) signs, from a session row it wrote, so a token always has a session
/// behind it. `SessionTokens::new` builds it from the verifier's key and domain, with random ids.
#[derive(Clone)]
pub(crate) struct JwtSigner {
    key: JwtKey,
    domain: JwtDomain,
    ids: Arc<dyn IdSource>,
}
impl fmt::Debug for JwtSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JwtSigner")
            .field("domain", &self.domain)
            .finish_non_exhaustive()
    }
}
impl JwtSigner {
    /// The signer of `verifier`'s key and domain, drawing unpredictable ids
    /// ([`RandomIdSource`](crate::tokens::RandomIdSource)), so the two can't disagree.
    pub(crate) fn of(verifier: &JwtVerifier) -> Self {
        Self::with_ids(
            verifier.key.clone(),
            verifier.domain.clone(),
            Arc::new(crate::tokens::RandomIdSource),
        )
    }

    /// A signer with its key, domain and id source; the crate's tests pass a fixed source.
    pub(crate) fn with_ids(key: JwtKey, domain: JwtDomain, ids: Arc<dyn IdSource>) -> Self {
        Self { key, domain, ids }
    }

    /// Whether its key is long enough for its domain's algorithm.
    ///
    /// # Errors
    /// `KeyTooShort` otherwise.
    pub(crate) fn check(&self) -> Result<()> {
        self.key.check(self.domain.algorithm)
    }

    /// A new refresh token id.
    pub(crate) fn next_refresh_jti(&self) -> Result<RefreshJti> {
        self.ids.next_id()
    }

    /// Signs the pair of `claims`. HMAC is deterministic, so the same claims give the same tokens.
    ///
    /// # Errors
    /// A mechanism error for an invalid key size, encoding, or token size.
    pub(crate) fn sign_pair(&self, pair: &PairClaims) -> Result<AuthTokenPair> {
        self.key.check(self.domain.algorithm)?;
        let mut claims = TokenClaims {
            sub: pair.subject,
            sid: pair.session.clone(),
            session_version: pair.version,
            token_type: AuthTokenType::Access,
            jti: None,
            restriction: pair.restriction,
            iat: pair.issued_at,
            exp: pair.access_expires_at,
            nbf: None,
            iss: self.domain.issuer.clone(),
            aud: self.domain.audience.clone(),
        };
        let access_token = encode_token(&claims, &self.key, self.domain.algorithm)?;
        claims.token_type = AuthTokenType::Refresh;
        claims.jti = Some(pair.refresh_jti.clone());
        claims.exp = pair.refresh_expires_at;
        let refresh_token = encode_token(&claims, &self.key, self.domain.algorithm)?;
        if self.domain.exceeds_budget(&access_token) || self.domain.exceeds_budget(&refresh_token) {
            return Err(AuthError::TokenTooLarge);
        }
        Ok(AuthTokenPair {
            access_token,
            refresh_token,
            refresh_jti: pair.refresh_jti.clone(),
            access_expires_at: pair.access_expires_at,
            refresh_expires_at: pair.refresh_expires_at,
        })
    }
}

/// Strict verifier: only signature-verified claims cross the validation boundary.
#[derive(Clone)]
pub struct JwtVerifier {
    key: JwtKey,
    domain: JwtDomain,
    leeway: JwtLeeway,
    clock: Arc<dyn TimeSource>,
}
impl fmt::Debug for JwtVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JwtVerifier")
            .field("domain", &self.domain)
            .field("leeway", &self.leeway)
            .finish_non_exhaustive()
    }
}
impl JwtVerifier {
    /// Creates a verifier of `domain`'s tokens that accepts `leeway` of clock skew, reading the
    /// process's time source (the one its `aster_forge_db::clock::Clock` wraps, #443).
    #[must_use]
    pub fn new(
        key: JwtKey,
        domain: JwtDomain,
        leeway: JwtLeeway,
        clock: Arc<dyn TimeSource>,
    ) -> Self {
        Self {
            key,
            domain,
            leeway,
            clock,
        }
    }
    /// Verifies signature, namespace, purpose, identifiers, and time boundaries.
    ///
    /// # Errors
    /// Returns a classified error without token/key material. Products additionally check live
    /// account/version state and live `sid` state when promising immediate session revocation.
    pub fn verify(&self, token: &str, expected: AuthTokenType) -> Result<VerifiedToken> {
        self.key.check(self.domain.algorithm)?;
        if self.domain.exceeds_budget(token) {
            return Err(AuthError::TokenTooLarge);
        }
        let payload = verify_compact(token, &self.key, self.domain.algorithm)?;
        let claims: TokenClaims = from_json_object(&payload)?;
        if claims.iss != self.domain.issuer {
            return Err(AuthError::IssuerMismatch);
        }
        if claims.aud != self.domain.audience {
            return Err(AuthError::AudienceMismatch);
        }
        if claims.token_type != expected {
            return Err(AuthError::WrongTokenType);
        }
        match (expected, &claims.jti) {
            (AuthTokenType::Refresh, None) => return Err(AuthError::MissingClaim),
            (AuthTokenType::Access, Some(_)) => return Err(AuthError::InvalidToken),
            _ => {}
        }
        if claims.iat < 0
            || claims.exp <= claims.iat
            || claims.nbf.is_some_and(|nbf| nbf < 0 || nbf >= claims.exp)
        {
            return Err(AuthError::InvalidToken);
        }
        let now = unix_seconds(&*self.clock)?;
        let leeway = self.leeway.as_secs();
        // Widen arithmetic: expiry near i64::MAX cannot wrap when combined with clock skew.
        let latest = i128::from(now).saturating_add(i128::from(leeway));
        if i128::from(claims.iat) > latest || claims.nbf.is_some_and(|nbf| i128::from(nbf) > latest)
        {
            return Err(AuthError::NotYetValid);
        }
        if i128::from(now) >= i128::from(claims.exp).saturating_add(i128::from(leeway)) {
            return Err(AuthError::Expired);
        }
        Ok(VerifiedToken(claims))
    }
}

/// The JOSE protected header of every token, one type for signing and verifying. Forge is the
/// only issuer, so it holds exactly the two fields Forge writes, in the order it writes them (the
/// issued bytes match the previous codec's fixtures), and any other field (`crit`, `b64`, `kid`,
/// an extension) is refused structurally.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JoseHeader {
    typ: JwtType,
    alg: JwsAlgorithm,
}

/// The `typ` Forge writes, and the only one it reads.
#[derive(Serialize, Deserialize)]
enum JwtType {
    #[serde(rename = "JWT")]
    Jwt,
}

/// The JWA `alg` names (RFC 7518) on the wire. Known names that are not the configured algorithm
/// are an [`AuthError::AlgorithmMismatch`]; anything else, `none` and wrong case included, is
/// `Unknown` and an [`AuthError::InvalidToken`]. Forge only writes the HMAC names, through
/// [`From<JwtAlgorithm>`].
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum JwsAlgorithm {
    #[serde(rename = "HS256")]
    Hs256,
    #[serde(rename = "HS384")]
    Hs384,
    #[serde(rename = "HS512")]
    Hs512,
    #[serde(rename = "RS256")]
    Rs256,
    #[serde(rename = "RS384")]
    Rs384,
    #[serde(rename = "RS512")]
    Rs512,
    #[serde(rename = "PS256")]
    Ps256,
    #[serde(rename = "PS384")]
    Ps384,
    #[serde(rename = "PS512")]
    Ps512,
    #[serde(rename = "ES256")]
    Es256,
    #[serde(rename = "ES384")]
    Es384,
    #[serde(rename = "EdDSA")]
    EdDsa,
    #[serde(other)]
    Unknown,
}

impl From<JwtAlgorithm> for HmacAlgorithm {
    fn from(algorithm: JwtAlgorithm) -> Self {
        match algorithm {
            JwtAlgorithm::Hs256 => Self::Sha256,
            JwtAlgorithm::Hs384 => Self::Sha384,
            JwtAlgorithm::Hs512 => Self::Sha512,
        }
    }
}

impl From<JwtAlgorithm> for JwsAlgorithm {
    fn from(algorithm: JwtAlgorithm) -> Self {
        match algorithm {
            JwtAlgorithm::Hs256 => Self::Hs256,
            JwtAlgorithm::Hs384 => Self::Hs384,
            JwtAlgorithm::Hs512 => Self::Hs512,
        }
    }
}

fn encode_token(claims: &TokenClaims, key: &JwtKey, algorithm: JwtAlgorithm) -> Result<String> {
    let header = serde_json::to_vec(&JoseHeader {
        typ: JwtType::Jwt,
        alg: algorithm.into(),
    })
    .map_err(|error| AuthError::Encoding(EncodingStep::Serialize(error).into()))?;
    let payload = serde_json::to_vec(claims)
        .map_err(|error| AuthError::Encoding(EncodingStep::Serialize(error).into()))?;
    let mut token = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header),
        URL_SAFE_NO_PAD.encode(payload),
    );
    let tag = hmac_sign(algorithm.into(), &key.0, token.as_bytes())
        .map_err(|error| AuthError::Encoding(EncodingStep::Sign(error).into()))?;
    token.push('.');
    token.push_str(&URL_SAFE_NO_PAD.encode(tag.as_bytes()));
    Ok(token)
}

/// Why a token could not be made: serializing its header or claims, or signing them. The steps
/// are this crate's own, so the type is opaque; `source()` is the serializer's or the HMAC
/// primitive's error. Neither carries key or claim material.
#[cfg(feature = "accounts")]
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct TokenEncodingError(#[from] EncodingStep);

/// The step that failed, behind [`TokenEncodingError`].
#[cfg(feature = "accounts")]
#[derive(Debug, thiserror::Error)]
enum EncodingStep {
    #[error("serializing the token's header or claims failed")]
    Serialize(#[source] serde_json::Error),
    #[error("signing the token failed")]
    Sign(#[source] aster_forge_crypto::CryptoError),
}

/// A `T` read only from a JSON object, in one pass. Derived `Deserialize` impls also read a
/// struct positionally from a JSON array; JOSE headers and JWT claims are objects, so anything but
/// an object is an invalid type.
struct ObjectOnly<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ObjectOnly<T> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
            type Value = T;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<T, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }

        deserializer
            .deserialize_map(ObjectVisitor(std::marker::PhantomData))
            .map(ObjectOnly)
    }
}

/// Parses `bytes` as one JSON object of type `T`; anything else is [`AuthError::InvalidToken`].
#[expect(
    clippy::map_err_ignore,
    reason = "a token is refused with one error whatever part failed: the cause is not an oracle \
              for crafting tokens"
)]
fn from_json_object<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice::<ObjectOnly<T>>(bytes)
        .map(|ObjectOnly(value)| value)
        .map_err(|_| AuthError::InvalidToken)
}

// The caller enforces the size budget and the configured algorithm's key length first.
#[expect(
    clippy::map_err_ignore,
    reason = "a token is refused with one error whatever part failed: which decode or the tag \
              check failed is not an oracle for crafting tokens"
)]
fn verify_compact(token: &str, key: &JwtKey, algorithm: JwtAlgorithm) -> Result<Vec<u8>> {
    let (signing_input, tag) = token.rsplit_once('.').ok_or(AuthError::InvalidToken)?;
    let (header, payload) = signing_input
        .split_once('.')
        .ok_or(AuthError::InvalidToken)?;
    if header.is_empty() || payload.is_empty() || tag.is_empty() || payload.contains('.') {
        return Err(AuthError::InvalidToken);
    }
    let header = URL_SAFE_NO_PAD
        .decode(header)
        .map_err(|_| AuthError::InvalidToken)?;
    let header: JoseHeader = from_json_object(&header)?;
    match header.alg {
        alg if alg == JwsAlgorithm::from(algorithm) => {}
        JwsAlgorithm::Unknown => return Err(AuthError::InvalidToken),
        // A known algorithm, but not the configured one: refused without being tried.
        JwsAlgorithm::Hs256
        | JwsAlgorithm::Hs384
        | JwsAlgorithm::Hs512
        | JwsAlgorithm::Rs256
        | JwsAlgorithm::Rs384
        | JwsAlgorithm::Rs512
        | JwsAlgorithm::Ps256
        | JwsAlgorithm::Ps384
        | JwsAlgorithm::Ps512
        | JwsAlgorithm::Es256
        | JwsAlgorithm::Es384
        | JwsAlgorithm::EdDsa => return Err(AuthError::AlgorithmMismatch),
    }
    let tag = URL_SAFE_NO_PAD
        .decode(tag)
        .map_err(|_| AuthError::InvalidToken)?;
    hmac_verify(algorithm.into(), &key.0, signing_input.as_bytes(), &tag)
        .map_err(|_| AuthError::InvalidToken)?;
    URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| AuthError::InvalidToken)
}

#[cfg(test)]
mod algorithm_tests;
#[cfg(test)]
mod contract_tests;
#[cfg(test)]
mod tests;
