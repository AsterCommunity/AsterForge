//! A sign-in between its two steps: [`PendingSignIn`] from the account's lock, [`SignedIn`] once
//! the second-factor step completed it, and [`NoSecondFactors`] for a product without them.

use aster_forge_db::DbError;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _, SchemaCheckError, SchemaGap};
use chrono::{DateTime, Utc};

use super::held::Held;
use super::model::Account;
use super::proof::Factors;
use crate::account::{AuthTxn, Precedes, stage};

mod probe;
#[cfg(all(test, feature = "mfa"))]
mod tests;

/// A first factor that still counts, on its account locked by
/// [`AccountStore::lock_first_factor`](super::AccountStore::lock_first_factor), at stage `S` of
/// the lock order. It signs nobody in: only the second-factor step completes it, in the same
/// transaction (`MfaStore::second_factor_in` with feature `mfa`, or [`NoSecondFactors::sign_in`]),
/// at the `Mfa` stage. Dropping it completes nothing.
///
/// Between the two steps a product locks its own flow row at the `Flow` stage, where
/// [`Self::auth`] gives the transaction; before it, there is none.
///
/// ```compile_fail,E0599
/// # fn pending(pending: aster_forge_auth::accounts::PendingSignIn<'_>) {
/// let _ = pending.auth(); // no transaction before the `Flow` stage
/// # }
/// ```
///
/// ```compile_fail,E0277
/// # fn copied<T: Clone>(_: &T) {}
/// # fn pending(pending: aster_forge_auth::accounts::PendingSignIn<'_>) {
/// copied(&pending);
/// # }
/// ```
#[derive(Debug)]
#[must_use = "a pending sign-in completes only through the second-factor step"]
pub struct PendingSignIn<'t, S = stage::Account> {
    held: Held<'t, S>,
    factors: Factors,
}

impl<'t, S> PendingSignIn<'t, S> {
    pub(super) const fn new(held: Held<'t, S>, factors: Factors) -> Self {
        Self { held, factors }
    }

    /// The account, as read under the lock.
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.held.account()
    }

    /// The store's clock, read once, after the lock.
    #[must_use]
    pub const fn locked_at(&self) -> DateTime<Utc> {
        self.held.locked_at()
    }

    /// Moves forward to stage `Next` of the lock order: `Flow` for the product's flow row,
    /// `Mfa` for the second-factor step.
    pub fn advance<Next>(self) -> PendingSignIn<'t, Next>
    where
        S: Precedes<Next>,
    {
        PendingSignIn {
            held: self.held.advance(),
            factors: self.factors,
        }
    }

    /// The lock and what the first factor proves, for the second-factor step.
    pub(crate) fn into_parts(self) -> (Held<'t, S>, Factors) {
        (self.held, self.factors)
    }
}

impl<'t> PendingSignIn<'t, stage::Flow> {
    /// The witness at the `Flow` stage, for the product's own flow row
    /// ([`AuthTxn::transaction`]).
    #[must_use = "the witness does nothing until a store method or `transaction()` uses it"]
    pub const fn auth(&self) -> &AuthTxn<'t, stage::Flow> {
        self.held.auth()
    }
}

/// A completed sign-in: the first factor and, where the account needs one, the second passed
/// under the account's lock in this transaction. Issue the session from [`Self::held`] in this
/// transaction. Only the second-factor step makes one.
///
/// ```compile_fail,E0277
/// # fn copied<T: Clone>(_: &T) {}
/// # fn signed_in(signed_in: aster_forge_auth::accounts::SignedIn<'_>) {
/// copied(&signed_in);
/// # }
/// ```
#[derive(Debug)]
#[must_use = "issue the session in this transaction"]
pub struct SignedIn<'t> {
    held: Held<'t, stage::Mfa>,
}

impl<'t> SignedIn<'t> {
    pub(crate) const fn new(held: Held<'t, stage::Mfa>) -> Self {
        Self { held }
    }

    /// The account's lock, at the `Mfa` stage, for the session's insert.
    #[must_use = "insert the session through the lock's transaction"]
    pub const fn held(&self) -> &Held<'t, stage::Mfa> {
        &self.held
    }

    /// The account's lock, to move on to later stages.
    pub fn into_held(self) -> Held<'t, stage::Mfa> {
        self.held
    }
}

/// The second-factor step of a product that has no second factors: its database has none of
/// Forge's second-factor tables (`mfa::migrations()`), so no account has one. A product that has
/// them uses `MfaStore` instead, and cannot make this ([`Self::connect`]).
#[derive(Clone, Debug)]
pub struct NoSecondFactors(());

/// Why [`NoSecondFactors::connect`] refused.
#[derive(Debug, thiserror::Error)]
pub enum NoSecondFactorsError {
    /// The database has a second-factor table: complete sign-ins through `MfaStore`.
    #[error("the database has second-factor tables: complete sign-ins through MfaStore")]
    SecondFactorsMigrated,
    /// The catalog could not be read.
    #[error("the second-factor tables could not be looked up")]
    Catalog(#[source] DbError),
}

impl NoSecondFactors {
    /// The step for the database `ready` verified, once its catalog shows none of Forge's
    /// second-factor tables. It asks the database itself, not `ready`'s verified set: a
    /// component that verifies only the account table still sees the TOTP table another one
    /// migrated. It decides once, here: turning on second factors means restarting every
    /// component, or one connected before keeps signing in without them.
    ///
    /// # Errors
    ///
    /// [`NoSecondFactorsError::SecondFactorsMigrated`] when either table, or anything of that
    /// name, exists; [`NoSecondFactorsError::Catalog`] when the catalog query failed.
    pub async fn connect(ready: &ForgeReady) -> Result<Self, NoSecondFactorsError> {
        // TODO(#530): ask `ForgeReady` for the missing tables instead of this stand-in store.
        // No table of its own, so it always connects; failing closed all the same.
        let Ok(probe::Catalog { db, clock }) = probe::Catalog::connect(ready) else {
            return Err(NoSecondFactorsError::SecondFactorsMigrated);
        };
        match aster_forge_db::schema::verify(&db, probe::tables(), clock).await {
            Err(SchemaCheckError::SchemaOutdated(outdated))
                if outdated
                    .gaps()
                    .iter()
                    .all(|gap| matches!(gap, SchemaGap::Table(_)))
                    && outdated.gaps().len() == probe::tables().len() =>
            {
                Ok(Self(()))
            }
            Err(SchemaCheckError::Catalog(error)) => Err(NoSecondFactorsError::Catalog(error)),
            _ => Err(NoSecondFactorsError::SecondFactorsMigrated),
        }
    }

    /// Completes `pending`: a password or a passkey signs in. A first factor recorded for a
    /// second-factor step ([`FirstFactor::from_mfa_flow`](super::FirstFactor::from_mfa_flow))
    /// does not: there is no second factor to pass. Nothing is written either way.
    #[must_use]
    pub fn sign_in<'t>(&self, pending: PendingSignIn<'t, stage::Mfa>) -> Option<SignedIn<'t>> {
        let (held, factors) = pending.into_parts();
        match factors {
            Factors::FirstOnly | Factors::Both => Some(SignedIn::new(held)),
            Factors::AwaitsSecond => None,
        }
    }
}
