//! The typed identifiers of the external auth tables: provider and identity ids, and an
//! identity's namespace and subject.

use super::{ExternalAuthField, Result, check_text};

/// The longest identity namespace, in bytes. Frozen with the unique index on namespace and
/// subject: `(512 + 255) × 4` bytes is just within `MySQL`'s 3072-byte index limit.
pub(crate) const NAMESPACE_MAX_BYTES: usize = 512;
/// The longest identity subject, in bytes (the provider drivers' limit).
pub(crate) const SUBJECT_MAX_BYTES: usize = 255;

/// The stored code of an id kind (a small integer: it keeps the prepared sign-ins' unique index
/// within `MySQL`'s key limit).
pub(crate) const fn id_kind_code(kind: crate::flow::IdKind) -> i16 {
    match kind {
        crate::flow::IdKind::OidcSub => 1,
        crate::flow::IdKind::GithubId => 2,
        crate::flow::IdKind::EntraOid => 3,
    }
}

/// The id kind of a stored code; `None` for a code this store does not write.
pub(crate) const fn id_kind_of(code: i16) -> Option<crate::flow::IdKind> {
    match code {
        1 => Some(crate::flow::IdKind::OidcSub),
        2 => Some(crate::flow::IdKind::GithubId),
        3 => Some(crate::flow::IdKind::EntraOid),
        _ => None,
    }
}

/// A product's external auth provider: the id of its provider row, which both products never
/// change. Forge keeps no foreign key to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderId(i64);

impl ProviderId {
    /// The provider with the product's row id `id`.
    #[must_use]
    pub const fn new(id: i64) -> Self {
        Self(id)
    }

    /// The product's row id.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The id of a linked external identity (its row in `aster_forge_external_auth_identities`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IdentityId(i64);

impl IdentityId {
    /// The identity with row id `id`, as a product received it earlier (a linked-accounts page
    /// listing the ids to unlink).
    #[must_use]
    pub const fn new(id: i64) -> Self {
        Self(id)
    }

    /// The row id.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for IdentityId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Who issues an identity's subject: an `OpenID` Connect issuer, `qq:<client id>`, or an `OAuth2`
/// provider's origin, as the drivers derive it. Compared byte for byte (case and trailing spaces
/// matter on every backend). 1 to 512 bytes, no control characters.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IdentityNamespace(String);

impl IdentityNamespace {
    /// Validates `value`, unchanged (no trimming or case folding).
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::InvalidEntry`] for an empty value, one over 512 bytes,
    /// or one with a control character.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        check_text(
            ExternalAuthField::IdentityNamespace,
            &value,
            NAMESPACE_MAX_BYTES,
            false,
        )?;
        Ok(Self(value))
    }

    /// A value read from the table, as stored.
    pub(crate) const fn stored(value: String) -> Self {
        Self(value)
    }

    /// The namespace.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An identity's subject at its provider (`sub`, a user id). Compared byte for byte. 1 to 255
/// bytes, no control characters. `Debug` hides it: it identifies a person at the provider.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct IdentitySubject(String);

impl std::fmt::Debug for IdentitySubject {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("IdentitySubject(<redacted>)")
    }
}

impl IdentitySubject {
    /// Validates `value`, unchanged (no trimming or case folding).
    ///
    /// # Errors
    ///
    /// [`super::ExternalAuthStoreError::InvalidEntry`] for an empty value, one over 255 bytes,
    /// or one with a control character.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        check_text(
            ExternalAuthField::IdentitySubject,
            &value,
            SUBJECT_MAX_BYTES,
            false,
        )?;
        Ok(Self(value))
    }

    /// A value read from the table, as stored.
    pub(crate) const fn stored(value: String) -> Self {
        Self(value)
    }

    /// The subject.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
