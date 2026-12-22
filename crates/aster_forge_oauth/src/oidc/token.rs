//! Type-level boundary between an unverified compact token and verified claims.

use super::OidcError;
use super::claims::{self, VerifiedClaims};
use super::jose::ParsedJws;
use aster_forge_crypto::SignatureVerifier;
use serde_json::{Map, Value};
use std::fmt;

pub(super) const USERINFO_MAX_BYTES: usize = 1024 * 1024;
const USERINFO_SUBJECT_MAX_BYTES: usize = 255;
const USERINFO_EMAIL_MAX_BYTES: usize = 2048;
const USERINFO_TEXT_MAX_BYTES: usize = 1024;

/// A syntactically valid, bounded compact JWS whose signature has not been checked.
///
/// This type exposes no payload or claims. Only [`super::OidcClient::validate_id_token`] can turn
/// it into [`VerifiedIdToken`].
pub struct UnverifiedIdToken {
    pub(super) parsed: ParsedJws,
}

impl UnverifiedIdToken {
    /// Parses only the compact JWS structure and protected header.
    ///
    /// # Errors
    ///
    /// Refuses oversized/malformed compact tokens, protected-header extensions, unsupported
    /// algorithms and invalid signature encoding.
    pub fn parse(token: &str) -> Result<Self, OidcError> {
        Ok(Self {
            parsed: ParsedJws::parse(token)?,
        })
    }

    /// The exact JOSE algorithm name from the protected header.
    #[must_use]
    pub fn algorithm(&self) -> &'static str {
        self.parsed.header.algorithm.jose_name()
    }

    /// The optional protected-header key ID.
    #[must_use]
    pub fn key_id(&self) -> Option<&str> {
        self.parsed.header.key_id.as_deref()
    }

    pub(crate) fn verify(self, verifier: &SignatureVerifier) -> Result<VerifiedPayload, OidcError> {
        verifier
            .verify(&self.parsed.signing_input, &self.parsed.signature)
            .map_err(|error| match error {
                aster_forge_crypto::SignatureError::InvalidSignatureEncoding => {
                    OidcError::InvalidSignatureEncoding
                }
                aster_forge_crypto::SignatureError::UnsupportedAlgorithm
                | aster_forge_crypto::SignatureError::AlgorithmKeyMismatch
                | aster_forge_crypto::SignatureError::InvalidPublicKey
                | aster_forge_crypto::SignatureError::InvalidSignature => {
                    OidcError::InvalidSignature
                }
            })?;
        Ok(VerifiedPayload {
            payload: self.parsed.payload()?,
            algorithm: verifier.algorithm(),
        })
    }
}

impl fmt::Debug for UnverifiedIdToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UnverifiedIdToken")
            .field("algorithm", &self.algorithm())
            .field("key_id", &self.key_id())
            .finish_non_exhaustive()
    }
}

pub(crate) struct VerifiedPayload {
    pub(crate) payload: Vec<u8>,
    pub(crate) algorithm: aster_forge_crypto::SignatureAlgorithm,
}

/// Claims that passed signature, issuer, audience, time, nonce and access-token-hash validation.
///
/// This type has no public constructor and cannot be deserialized. Provider adapters may read its
/// typed accessors or an already verified extension claim, but cannot change the identity.
pub struct VerifiedIdToken {
    claims: VerifiedClaims,
}

impl VerifiedIdToken {
    #[expect(
        clippy::too_many_arguments,
        reason = "the internal constructor requires every independent validation input"
    )]
    pub(crate) fn from_verified_payload(
        payload: &VerifiedPayload,
        expected_issuer: &str,
        issuer_policy: &dyn super::IssuerPolicy,
        client_id: &str,
        expected_nonce: &str,
        access_token: &str,
        now: i64,
        skew_seconds: i64,
    ) -> Result<Self, OidcError> {
        let claims = claims::validate(
            &payload.payload,
            expected_issuer,
            issuer_policy,
            client_id,
            expected_nonce,
            access_token,
            now,
            skew_seconds,
            payload.algorithm,
        )?;
        Ok(Self { claims })
    }

    /// The exact signed issuer, without normalization.
    #[must_use]
    pub fn issuer(&self) -> &str {
        self.claims.issuer()
    }

    /// The exact signed subject, without normalization.
    #[must_use]
    pub fn subject(&self) -> &str {
        self.claims.subject()
    }

    /// The signed email claim, if present.
    #[must_use]
    pub fn email(&self) -> Option<&str> {
        self.claims.email()
    }

    /// The signed `email_verified` boolean, if present.
    #[must_use]
    pub fn email_verified(&self) -> Option<bool> {
        self.claims.email_verified()
    }

    /// The signed display name, if present.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.claims.name()
    }

    /// The signed preferred username, if present.
    #[must_use]
    pub fn preferred_username(&self) -> Option<&str> {
        self.claims.preferred_username()
    }

    /// Reads an extension claim from the payload that passed every mandatory validation.
    #[must_use]
    pub fn claim(&self, name: &str) -> Option<&Value> {
        self.claims.claim(name)
    }
}

impl fmt::Debug for VerifiedIdToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("VerifiedIdToken(<validated>)")
    }
}

/// `UserInfo` claims whose `sub` matched an already-verified ID token.
///
/// This type has no public constructor and cannot be deserialized. Only
/// [`super::OidcClient::fetch_userinfo`] can create it after the complete `UserInfo` response has been
/// validated.
pub struct VerifiedUserInfo {
    subject: String,
    email: Option<String>,
    email_verified: Option<bool>,
    name: Option<String>,
    preferred_username: Option<String>,
}

impl VerifiedUserInfo {
    pub(super) fn from_payload(
        payload: &[u8],
        verified: &VerifiedIdToken,
    ) -> Result<Self, OidcError> {
        if payload.len() > USERINFO_MAX_BYTES {
            return Err(OidcError::UserInfoTooLarge);
        }
        let value = crate::json::parse(payload, 32).ok_or(OidcError::InvalidUserInfo)?;
        let object = value.as_object().ok_or(OidcError::InvalidUserInfo)?;
        let subject = match object.get("sub") {
            Some(Value::String(subject)) => subject.as_str(),
            Some(_) | None => return Err(OidcError::InvalidUserInfoSubject),
        };
        let subject = validate_userinfo_subject(verified, Some(subject))?.to_owned();
        let email = optional_userinfo_string(object, "email", USERINFO_EMAIL_MAX_BYTES)?;
        let email_verified = match object.get("email_verified") {
            None => None,
            Some(Value::Bool(value)) => Some(*value),
            Some(_) => return Err(OidcError::InvalidUserInfoClaim("email_verified")),
        };
        let name = optional_userinfo_string(object, "name", USERINFO_TEXT_MAX_BYTES)?;
        let preferred_username =
            optional_userinfo_string(object, "preferred_username", USERINFO_TEXT_MAX_BYTES)?;
        Ok(Self {
            subject,
            email,
            email_verified,
            name,
            preferred_username,
        })
    }

    /// The exact `sub` that matched the verified ID token.
    #[must_use]
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// The exact `email` claim, when present.
    #[must_use]
    pub fn email(&self) -> Option<&str> {
        self.email.as_deref()
    }

    /// The exact `email_verified` claim, when present.
    #[must_use]
    pub const fn email_verified(&self) -> Option<bool> {
        self.email_verified
    }

    /// The exact `name` claim, when present.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The exact `preferred_username` claim, when present.
    #[must_use]
    pub fn preferred_username(&self) -> Option<&str> {
        self.preferred_username.as_deref()
    }
}

impl fmt::Debug for VerifiedUserInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("VerifiedUserInfo(<validated>)")
    }
}

pub(super) fn validate_userinfo_subject<'a>(
    verified: &VerifiedIdToken,
    subject: Option<&'a str>,
) -> Result<&'a str, OidcError> {
    let subject = subject
        .filter(|subject| {
            !subject.is_empty()
                && subject.len() <= USERINFO_SUBJECT_MAX_BYTES
                && !subject.chars().any(char::is_control)
        })
        .ok_or(OidcError::InvalidUserInfoSubject)?;
    if subject != verified.subject() {
        return Err(OidcError::UserInfoSubjectMismatch);
    }
    Ok(subject)
}

fn optional_userinfo_string(
    object: &Map<String, Value>,
    claim: &'static str,
    max_bytes: usize,
) -> Result<Option<String>, OidcError> {
    match object.get(claim) {
        None => Ok(None),
        Some(Value::String(value))
            if !value.is_empty()
                && value.len() <= max_bytes
                && !value.chars().any(char::is_control) =>
        {
            Ok(Some(value.clone()))
        }
        Some(_) => Err(OidcError::InvalidUserInfoClaim(claim)),
    }
}
