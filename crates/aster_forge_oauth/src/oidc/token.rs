//! Type-level boundary between an unverified compact token and verified claims.

use super::OidcError;
use super::claims::{self, VerifiedClaims};
use super::jose::ParsedJws;
use aster_forge_crypto::SignatureVerifier;
use serde_json::Value;
use std::fmt;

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
