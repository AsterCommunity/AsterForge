//! The admission of a verified login: the store of the accounts decides it, and an outdated hash
//! is replaced only then ([`CredentialVerifier::admit`]).

use std::future::Future;

use super::{CredentialError, CredentialVerifier, IdentifierParser, VerifiedCredential};
use crate::credentials::PasswordHash;

/// The product's store of the accounts a verifier signs in: whether it admits a login, and the
/// replacement of an outdated hash. `AccountStore` is the one for Forge's accounts
/// (`LoginAccount`); a product implements it for accounts in its own table (for example
/// `WebDAV` accounts).
pub trait LoginStore<A> {
    /// Why a login is refused (for `AccountStore`, the lifecycle's `Reason`).
    type Refusal;
    /// The store's failure.
    type Error;

    /// Why the store refuses `account`'s login now, as the lookup read it; `None` admits it.
    /// It must be the rule the store applies when it signs the account in, so an admission that
    /// would end in a refusal costs no hash.
    ///
    /// # Errors
    ///
    /// The store's failure to decide.
    fn refusal(&self, account: &A) -> Result<Option<Self::Refusal>, Self::Error>;

    /// Replaces `account`'s password hash with `new` while it is still the hash the lookup read,
    /// and writes nothing otherwise: a password changed or removed meanwhile is never undone.
    fn replace_hash(
        &self,
        account: &A,
        new: &PasswordHash,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// What [`CredentialVerifier::admit`] decided.
#[derive(Debug)]
#[must_use]
pub enum Admission<A, I, R> {
    /// The store admitted the login; an outdated hash was replaced first.
    Admitted(Admitted<A, I>),
    /// The store refused it, and nothing was hashed or written.
    Refused(R),
}

/// A login the store admitted: the only way to the account a password verified, and to a
/// password first factor (`FirstFactor::password`). `Debug` hides the account and the login
/// identifier, as [`VerifiedCredential`]'s does.
pub struct Admitted<A, I> {
    account: A,
    identifier: I,
}

impl<A, I> std::fmt::Debug for Admitted<A, I> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Admitted")
            .field("account", &"<redacted>")
            .field("identifier", &"<redacted>")
            .finish()
    }
}

impl<A, I> Admitted<A, I> {
    /// The admitted account.
    #[must_use]
    pub const fn account(&self) -> &A {
        &self.account
    }

    /// The admitted account, owned.
    #[must_use]
    pub fn into_account(self) -> A {
        self.account
    }

    /// The parsed identifier the account was looked up by.
    #[must_use]
    pub const fn identifier(&self) -> &I {
        &self.identifier
    }
}

impl<P: IdentifierParser> CredentialVerifier<P> {
    /// Admits a verified login through `store`, after the product's own checks of
    /// [`VerifiedCredential::account`]: the one way to the account.
    ///
    /// 1. `store` decides on the account as the lookup read it ([`LoginStore::refusal`]). A
    ///    refusal returns at once, nothing hashed: a refused account's right password costs what
    ///    a wrong one does, so the timing does not tell them apart.
    /// 2. When the stored hash was outdated, the password that verified is hashed again with the
    ///    verifier's runtime and [`LoginStore::replace_hash`] stores it, fenced on the hash the
    ///    lookup read.
    ///
    /// For Forge's accounts the rule is the locked sign-in's (`AccountStore::lock_first_factor`,
    /// the lifecycle's `Event::SignIn`), read here without the lock; the lock decides again. An
    /// account whose state changes in between costs at most one hash more.
    ///
    /// # Errors
    ///
    /// [`CredentialError::Lookup`] carrying the store's error, or
    /// [`CredentialError::PasswordWork`] when the hash workers are closed or failed. The login is
    /// not admitted then; a hash already stored stays (it is the same password).
    pub async fn admit<A, S>(
        &self,
        accepted: VerifiedCredential<A, P::Identifier>,
        store: &S,
    ) -> Result<Admission<A, P::Identifier, S::Refusal>, CredentialError<S::Error>>
    where
        S: LoginStore<A>,
    {
        let VerifiedCredential {
            account,
            identifier,
            rehash,
        } = accepted;
        if let Some(refusal) = store.refusal(&account).map_err(CredentialError::Lookup)? {
            return Ok(Admission::Refused(refusal));
        }
        if let Some(password) = rehash {
            let new = self
                .hasher
                .hash_password(&password)
                .await
                .map_err(CredentialError::PasswordWork)?;
            store
                .replace_hash(&account, &new)
                .await
                .map_err(CredentialError::Lookup)?;
        }
        Ok(Admission::Admitted(Admitted {
            account,
            identifier,
        }))
    }
}
