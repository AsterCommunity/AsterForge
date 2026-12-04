//! The external auth tables and their stores (feature `store`).
//!
//! - `aster_forge_external_auth_identities`: which product account an external identity
//!   (namespace and subject) is linked to, through which provider. [`ExternalIdentityStore`] is
//!   public for reads and deletes; linking and signing in happen only through the sign-in kernel
//!   of this crate, so those methods are crate-private.
//! - `aster_forge_external_auth_login_flows` and `aster_forge_external_auth_pending_flows`: the
//!   short-lived state of a sign-in, used only by the kernel (crate-private).
//!
//! Every write takes auth's [`AuthTxn`](aster_forge_auth::AuthTxn) witness at its stage of the
//! global lock order (account → **flow** → mfa → cooldown → token → **identity**), locks its row
//! first and reads the clock after the lock, so a write that waited records the time it ran at.
//! Stored times are whole seconds. There are no foreign keys to the product's accounts or
//! providers (RFC 0001): the product calls the deletes its foreign-key cascades did before.

use aster_forge_auth::Clock;
use aster_forge_db::DbError;
use aster_forge_db::schema::ReverseDns;
use chrono::{DateTime, Utc};

mod entity;
mod flows;
mod identities;
mod types;

#[cfg(all(test, feature = "migrations"))]
mod tests;

pub use identities::{
    ExternalIdentity, ExternalIdentityStore, IdentityCursor, IdentityPage, MAX_IDENTITY_PAGE,
};
pub use types::{IdentityId, IdentityNamespace, IdentitySubject, ProviderId};

pub(crate) use entity::{identity, login_flow, pending_flow};
#[cfg(feature = "migrations")]
pub(crate) use flows::ExternalAuthFlowStore;

/// The external auth domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.external_auth/<entry>`) and the stores' `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.external_auth");

/// The latest second every backend stores: 9999-12-31T23:59:59Z, where `MySQL`'s `datetime(6)`
/// ends.
const STORED_MAX_SECS: i64 = 253_402_300_799;

/// The value an [`ExternalAuthStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExternalAuthField {
    /// An identity namespace (issuer, `qq:<client id>` or `OAuth2` origin).
    IdentityNamespace,
    /// An identity's subject at its provider.
    IdentitySubject,
    /// The email snapshot of an identity, or the email a provider asserted.
    Email,
    /// The display name snapshot of an identity, or the name a provider asserted.
    DisplayName,
    /// The username a provider suggested.
    PreferredUsername,
    /// An `OpenID` Connect nonce.
    Nonce,
    /// A PKCE code verifier.
    PkceVerifier,
    /// The redirect URI of a sign-in.
    RedirectUri,
    /// Where the browser returns after a sign-in.
    ReturnPath,
    /// The lifetime of a flow.
    Lifetime,
}

impl std::fmt::Display for ExternalAuthField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::IdentityNamespace => "external identity namespace",
            Self::IdentitySubject => "external identity subject",
            Self::Email => "external identity email",
            Self::DisplayName => "external identity display name",
            Self::PreferredUsername => "external identity preferred username",
            Self::Nonce => "external sign-in nonce",
            Self::PkceVerifier => "external sign-in PKCE verifier",
            Self::RedirectUri => "external sign-in redirect URI",
            Self::ReturnPath => "external sign-in return path",
            Self::Lifetime => "external sign-in flow lifetime",
        })
    }
}

/// Why an [`ExternalAuthField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExternalAuthFieldProblem {
    /// The value is empty.
    Empty,
    /// The value is longer than its column holds.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The value contains a control character (NUL included, which `PostgreSQL` cannot store).
    ContainsControl,
    /// The number is zero.
    NotPositive,
    /// The time the value leads to lies after 9999-12-31, the last time every backend stores.
    OutsideStoredRange,
}

impl std::fmt::Display for ExternalAuthFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::ContainsControl => formatter.write_str("must not contain control characters"),
            Self::NotPositive => formatter.write_str("must be positive"),
            Self::OutsideStoredRange => formatter.write_str("must not lead past 9999-12-31 (UTC)"),
        }
    }
}

/// Errors of the external auth stores. `Display` never shows identities, secrets or driver text:
/// [`Self::InvalidEntry`] names the field and the rule, and [`Self::Database`] keeps the driver
/// error as its `source()`.
///
/// A refused flow or identity (unknown, expired, consumed, another browser, another provider) is
/// never an error: it is an outcome of the method.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExternalAuthStoreError {
    /// A request value was refused before the database was touched; nothing was written.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: ExternalAuthField,
        /// Why it was refused.
        problem: ExternalAuthFieldProblem,
    },
    /// The clock failed or reads before the epoch or after 9999-12-31, the last time every
    /// backend stores.
    #[error("the clock is outside the range the external auth stores can use")]
    Clock,
    /// A database operation failed. The [`DbError`] (its `source()`) carries Forge's
    /// classification: retryable or not, commit outcome unknown, driver error kind.
    #[error("the external auth database operation failed")]
    Database(#[from] DbError),
}

/// The result type of the external auth stores.
type Result<T> = std::result::Result<T, ExternalAuthStoreError>;

const fn invalid(
    field: ExternalAuthField,
    problem: ExternalAuthFieldProblem,
) -> ExternalAuthStoreError {
    ExternalAuthStoreError::InvalidEntry { field, problem }
}

fn database(error: sea_orm::DbErr) -> ExternalAuthStoreError {
    ExternalAuthStoreError::Database(DbError::from(error))
}

/// Checks a stored text: at most `max_bytes` bytes and no control character; empty only when
/// `allow_empty`.
fn check_text(
    field: ExternalAuthField,
    value: &str,
    max_bytes: usize,
    allow_empty: bool,
) -> Result<()> {
    if value.is_empty() && !allow_empty {
        return Err(invalid(field, ExternalAuthFieldProblem::Empty));
    }
    if value.len() > max_bytes {
        return Err(invalid(
            field,
            ExternalAuthFieldProblem::TooLong { max_bytes },
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(invalid(field, ExternalAuthFieldProblem::ContainsControl));
    }
    Ok(())
}

/// One clock reading in whole seconds, within what every backend stores.
fn read_clock(clock: &dyn Clock) -> Result<DateTime<Utc>> {
    let unix = clock
        .now_unix_seconds()
        .map_err(|_| ExternalAuthStoreError::Clock)?;
    if !(0..=STORED_MAX_SECS).contains(&unix) {
        return Err(ExternalAuthStoreError::Clock);
    }
    DateTime::from_timestamp(unix, 0).ok_or(ExternalAuthStoreError::Clock)
}
