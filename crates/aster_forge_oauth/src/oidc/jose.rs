#![expect(
    clippy::map_err_ignore,
    reason = "JOSE errors deliberately collapse algorithm-library failures to fixed causes"
)]

//! Strict compact-JWS parsing. Payload bytes remain inaccessible until signature verification.

use aster_forge_crypto::SignatureAlgorithm;
use base64::Engine as _;

const MAX_TOKEN_BYTES: usize = 64 * 1024;
const MAX_HEADER_BYTES: usize = 8 * 1024;
const MAX_SIGNATURE_BYTES: usize = 2 * 1024;

pub(crate) struct ParsedJws {
    pub(crate) header: JoseHeader,
    pub(crate) signing_input: Vec<u8>,
    pub(crate) signature: Vec<u8>,
    payload_segment: String,
}

pub(crate) struct JoseHeader {
    pub(crate) algorithm: SignatureAlgorithm,
    pub(crate) key_id: Option<String>,
}

impl JoseHeader {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, crate::oidc::OidcError> {
        use crate::oidc::OidcError;

        if bytes.is_empty() || bytes.len() > MAX_HEADER_BYTES {
            return Err(OidcError::InvalidJoseHeader);
        }
        let value = crate::json::parse(bytes, 8).ok_or(OidcError::InvalidJoseHeader)?;
        let object = value.as_object().ok_or(OidcError::InvalidJoseHeader)?;
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "alg" | "kid" | "typ"))
        {
            return Err(OidcError::InvalidJoseHeader);
        }
        let algorithm_name = object
            .get("alg")
            .and_then(serde_json::Value::as_str)
            .ok_or(OidcError::InvalidJoseHeader)?;
        let algorithm = SignatureAlgorithm::from_jose_name(algorithm_name)
            .map_err(|_| OidcError::UnsupportedAlgorithm)?;
        let key_id = match object.get("kid") {
            None => None,
            Some(serde_json::Value::String(value))
                if !value.is_empty()
                    && value.len() <= 256
                    && !value.chars().any(char::is_control) =>
            {
                Some(value.clone())
            }
            Some(_) => return Err(OidcError::InvalidJoseHeader),
        };
        match object.get("typ") {
            None => {}
            Some(serde_json::Value::String(value)) if value.eq_ignore_ascii_case("JWT") => {}
            Some(_) => return Err(OidcError::InvalidJoseHeader),
        }
        Ok(Self { algorithm, key_id })
    }
}

impl ParsedJws {
    pub(crate) fn parse(token: &str) -> Result<Self, crate::oidc::OidcError> {
        use crate::oidc::OidcError;

        if token.len() > MAX_TOKEN_BYTES {
            return Err(OidcError::IdTokenTooLarge);
        }
        if !token.is_ascii() {
            return Err(OidcError::MalformedIdToken);
        }
        let mut segments = token.split('.');
        let header_segment = segments.next().ok_or(OidcError::MalformedIdToken)?;
        let payload_segment = segments.next().ok_or(OidcError::MalformedIdToken)?;
        let signature_segment = segments.next().ok_or(OidcError::MalformedIdToken)?;
        if segments.next().is_some()
            || header_segment.is_empty()
            || payload_segment.is_empty()
            || signature_segment.is_empty()
        {
            return Err(OidcError::MalformedIdToken);
        }
        let header_bytes = decode_base64url(header_segment, MAX_HEADER_BYTES)
            .ok_or(OidcError::InvalidJoseHeader)?;
        let signature = decode_base64url(signature_segment, MAX_SIGNATURE_BYTES)
            .ok_or(OidcError::InvalidSignatureEncoding)?;
        let header = JoseHeader::parse(&header_bytes)?;
        let mut signing_input = Vec::with_capacity(
            header_segment
                .len()
                .saturating_add(payload_segment.len())
                .saturating_add(1),
        );
        signing_input.extend_from_slice(header_segment.as_bytes());
        signing_input.push(b'.');
        signing_input.extend_from_slice(payload_segment.as_bytes());
        Ok(Self {
            header,
            signing_input,
            signature,
            payload_segment: payload_segment.to_owned(),
        })
    }

    pub(crate) fn payload(self) -> Result<Vec<u8>, crate::oidc::OidcError> {
        decode_base64url(&self.payload_segment, MAX_TOKEN_BYTES)
            .ok_or(crate::oidc::OidcError::MalformedClaims)
    }
}

pub(crate) fn decode_base64url(value: &str, max_bytes: usize) -> Option<Vec<u8>> {
    if value.is_empty()
        || value.len()
            > max_bytes
                .saturating_mul(4)
                .saturating_div(3)
                .saturating_add(4)
    {
        return None;
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .ok()?;
    if decoded.len() > max_bytes
        || base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&decoded) != value
    {
        return None;
    }
    Some(decoded)
}

/// Decodes a bounded `Base64URL` value.
pub(crate) fn decode_bounded(value: &str, max_bytes: usize) -> Option<Vec<u8>> {
    decode_base64url(value, max_bytes)
}
