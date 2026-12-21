//! Verification of signed ID-token claims after the JWS signature succeeds.

use super::jose::decode_bounded;
use super::{DEFAULT_MAX_ID_TOKEN_AGE_SECONDS, OidcError};
use aster_forge_crypto::SignatureAlgorithm;
use serde_json::{Map, Value};

const MAX_CLAIMS_BYTES: usize = 64 * 1024;
const ISSUER_MAX_BYTES: usize = 512;
const SUBJECT_MAX_BYTES: usize = 255;

pub(crate) struct VerifiedClaims {
    issuer: String,
    subject: String,
    email: Option<String>,
    email_verified: Option<bool>,
    name: Option<String>,
    preferred_username: Option<String>,
    raw: Map<String, Value>,
}

impl VerifiedClaims {
    pub(crate) fn issuer(&self) -> &str {
        &self.issuer
    }

    pub(crate) fn subject(&self) -> &str {
        &self.subject
    }

    pub(crate) fn email(&self) -> Option<&str> {
        self.email.as_deref()
    }

    pub(crate) fn email_verified(&self) -> Option<bool> {
        self.email_verified
    }

    pub(crate) fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub(crate) fn preferred_username(&self) -> Option<&str> {
        self.preferred_username.as_deref()
    }

    pub(crate) fn claim(&self, name: &str) -> Option<&Value> {
        self.raw.get(name)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "all values are explicit inputs of one pure claim-validation decision"
)]
pub(crate) fn validate(
    payload: &[u8],
    expected_issuer: &str,
    issuer_policy: &dyn super::IssuerPolicy,
    client_id: &str,
    expected_nonce: &str,
    access_token: &str,
    now: i64,
    skew_seconds: i64,
    algorithm: SignatureAlgorithm,
) -> Result<VerifiedClaims, OidcError> {
    if payload.len() > MAX_CLAIMS_BYTES {
        return Err(OidcError::IdTokenTooLarge);
    }
    let value = crate::json::parse(payload, 32).ok_or(OidcError::MalformedClaims)?;
    let object = value.as_object().ok_or(OidcError::MalformedClaims)?;

    let issuer = bounded_string(object, "iss", ISSUER_MAX_BYTES)?;
    if !issuer_policy.accepts_id_token(expected_issuer, issuer) {
        return Err(OidcError::IssuerMismatch);
    }
    let subject = bounded_string(object, "sub", SUBJECT_MAX_BYTES)?;

    let audiences = audiences(object)?;
    if !audiences.iter().any(|audience| audience == client_id) {
        return Err(OidcError::AudienceMismatch);
    }
    let authorized_party = optional_bounded_string(object, "azp", 2048)?;
    if audiences.len() > 1 && authorized_party.is_none() {
        return Err(OidcError::AuthorizedPartyMismatch);
    }
    if authorized_party.is_some_and(|party| party != client_id) {
        return Err(OidcError::AuthorizedPartyMismatch);
    }

    let expires_at = required_integer(object, "exp")?;
    let issued_at = required_integer(object, "iat")?;
    let now = i128::from(now);
    let skew = i128::from(skew_seconds);
    if now >= i128::from(expires_at).saturating_add(skew) {
        return Err(OidcError::Expired);
    }
    if i128::from(issued_at) > now.saturating_add(skew) {
        return Err(OidcError::IssuedInFuture);
    }
    if now.saturating_sub(i128::from(issued_at))
        > i128::from(DEFAULT_MAX_ID_TOKEN_AGE_SECONDS).saturating_add(skew)
    {
        return Err(OidcError::IssuedTooLongAgo);
    }
    if let Some(not_before) = optional_integer(object, "nbf")?
        && i128::from(not_before) > now.saturating_add(skew)
    {
        return Err(OidcError::NotYetValid);
    }

    match object.get("nonce") {
        Some(Value::String(nonce))
            if valid_bounded_text(expected_nonce, 1024)
                && valid_bounded_text(nonce, 1024)
                && nonce == expected_nonce => {}
        Some(Value::String(_)) | None => return Err(OidcError::NonceMismatch),
        Some(_) => return Err(OidcError::InvalidClaim("nonce")),
    }

    if let Some(at_hash) = object.get("at_hash") {
        let at_hash = at_hash.as_str().ok_or(OidcError::InvalidClaim("at_hash"))?;
        verify_at_hash(at_hash, access_token, algorithm)?;
    }

    let email = optional_bounded_string(object, "email", 2048)?.map(str::to_owned);
    let email_verified = match object.get("email_verified") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return Err(OidcError::InvalidClaim("email_verified")),
    };
    let name = optional_bounded_string(object, "name", 1024)?.map(str::to_owned);
    let preferred_username =
        optional_bounded_string(object, "preferred_username", 1024)?.map(str::to_owned);

    Ok(VerifiedClaims {
        issuer: issuer.to_owned(),
        subject: subject.to_owned(),
        email,
        email_verified,
        name,
        preferred_username,
        raw: object.clone(),
    })
}

fn verify_at_hash(
    encoded: &str,
    access_token: &str,
    algorithm: SignatureAlgorithm,
) -> Result<(), OidcError> {
    let (digest, half): (Vec<u8>, usize) = match algorithm {
        SignatureAlgorithm::Rs256 | SignatureAlgorithm::Ps256 | SignatureAlgorithm::Es256 => {
            let mut hasher = aster_forge_crypto::Sha256Hasher::new();
            hasher.update(access_token.as_bytes());
            let digest = hasher.finalize();
            (digest.to_vec(), 16)
        }
        SignatureAlgorithm::Es384 => {
            let mut hasher = aster_forge_crypto::Sha384Hasher::new();
            hasher.update(access_token.as_bytes());
            let digest = hasher.finalize();
            (digest.to_vec(), 24)
        }
        SignatureAlgorithm::EdDsa => return Err(OidcError::AccessTokenHashUnsupported),
    };
    let expected = decode_bounded(encoded, 64).ok_or(OidcError::InvalidClaim("at_hash"))?;
    let expected_half = digest
        .get(..half)
        .ok_or(OidcError::AccessTokenHashMismatch)?;
    if !aster_forge_crypto::constant_time_eq(&expected, expected_half) {
        return Err(OidcError::AccessTokenHashMismatch);
    }
    Ok(())
}

fn audiences(object: &Map<String, Value>) -> Result<Vec<String>, OidcError> {
    match object.get("aud") {
        Some(Value::String(value)) if valid_bounded_text(value, 2048) => Ok(vec![value.clone()]),
        Some(Value::Array(values)) if !values.is_empty() && values.len() <= 32 => {
            let mut audiences = Vec::with_capacity(values.len());
            for value in values {
                let value = value
                    .as_str()
                    .filter(|value| valid_bounded_text(value, 2048))
                    .ok_or(OidcError::InvalidClaim("aud"))?;
                audiences.push(value.to_owned());
            }
            Ok(audiences)
        }
        Some(_) | None => Err(OidcError::InvalidClaim("aud")),
    }
}

fn required_integer(object: &Map<String, Value>, claim: &'static str) -> Result<i64, OidcError> {
    optional_integer(object, claim)?.ok_or(OidcError::MissingClaim(claim))
}

fn optional_integer(
    object: &Map<String, Value>,
    claim: &'static str,
) -> Result<Option<i64>, OidcError> {
    match object.get(claim) {
        None => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .filter(|value| *value >= 0)
            .map(Some)
            .ok_or(OidcError::InvalidClaim(claim)),
        Some(_) => Err(OidcError::InvalidClaim(claim)),
    }
}

fn bounded_string<'a>(
    object: &'a Map<String, Value>,
    claim: &'static str,
    max: usize,
) -> Result<&'a str, OidcError> {
    match object.get(claim) {
        None => Err(OidcError::MissingClaim(claim)),
        Some(Value::String(value)) if valid_bounded_text(value, max) => Ok(value),
        Some(_) => Err(OidcError::InvalidClaim(claim)),
    }
}

fn optional_bounded_string<'a>(
    object: &'a Map<String, Value>,
    claim: &'static str,
    max: usize,
) -> Result<Option<&'a str>, OidcError> {
    match object.get(claim) {
        None => Ok(None),
        Some(Value::String(value)) if valid_bounded_text(value, max) => Ok(Some(value)),
        Some(_) => Err(OidcError::InvalidClaim(claim)),
    }
}

fn valid_bounded_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}
