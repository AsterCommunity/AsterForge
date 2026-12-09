//! A sign-in between its two steps: [`PendingSignIn`] from the account's lock, [`SignedIn`] (a new
//! session) or [`Reverified`] (in place) once the second-factor step completed it, and
//! [`NoSecondFactors`] for a product without second factors.

use aster_forge_db::DbError;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _, SchemaCheckError, SchemaGap};
use chrono::{DateTime, Utc};

use super::held::Held;
use super::model::Account;
use super::proof::Factors;
use crate::SessionId;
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
pub struct PendingSignIn<'t, S = stage::Account, P = NewSession> {
    held: Held<'t, S>,
    factors: Factors,
    purpose: P,
}

impl<'t, S, P> PendingSignIn<'t, S, P> {
    pub(super) const fn new(held: Held<'t, S>, factors: Factors, purpose: P) -> Self {
        Self {
            held,
            factors,
            purpose,
        }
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
    pub fn advance<Next>(self) -> PendingSignIn<'t, Next, P>
    where
        S: Precedes<Next>,
    {
        PendingSignIn {
            held: self.held.advance(),
            factors: self.factors,
            purpose: self.purpose,
        }
    }
}

impl<'t, P: SignInPurpose> PendingSignIn<'t, stage::Mfa, P> {
    /// What the first factor proves, for the second-factor step.
    pub(crate) const fn factors(&self) -> Factors {
        self.factors
    }

    /// The witness, for the second-factor step's own reads and writes.
    #[cfg(feature = "mfa")]
    pub(crate) const fn step_auth(&self) -> &AuthTxn<'t, stage::Mfa> {
        self.held.auth()
    }

    /// Completes the sign-in: only the second-factor step calls it, once the second factor
    /// passed or the account needs none.
    pub(crate) fn complete(self) -> P::Done<'t> {
        purpose::Complete::complete(self.purpose, self.held)
    }
}

impl<'t, P> PendingSignIn<'t, stage::Flow, P> {
    /// The witness at the `Flow` stage, for the product's own flow row
    /// ([`AuthTxn::transaction`]).
    #[must_use = "the witness does nothing until a store method or `transaction()` uses it"]
    pub const fn auth(&self) -> &AuthTxn<'t, stage::Flow> {
        self.held.auth()
    }
}

/// What a pending sign-in completes into: [`NewSession`] or [`InPlace`]. Sealed.
pub trait SignInPurpose: purpose::Complete {}

/// The seal of [`SignInPurpose`] and the completion only the second-factor step calls.
pub(crate) mod purpose {
    use super::{Held, stage};

    /// What a completed sign-in gives.
    pub trait Complete {
        /// [`super::SignedIn`] or [`super::Reverified`].
        type Done<'t>: std::fmt::Debug;

        /// Completes the sign-in on `held`.
        fn complete(self, held: Held<'_, stage::Mfa>) -> Self::Done<'_>;
    }
}

/// A sign-in that issues a new session ([`super::AccountStore::lock_first_factor`]): it completes
/// into a [`SignedIn`].
#[derive(Debug)]
pub struct NewSession(());

impl NewSession {
    pub(super) const fn new() -> Self {
        Self(())
    }
}

impl SignInPurpose for NewSession {}

impl purpose::Complete for NewSession {
    type Done<'t> = SignedIn<'t>;

    fn complete(self, held: Held<'_, stage::Mfa>) -> SignedIn<'_> {
        SignedIn { held }
    }
}

/// A signed-in user confirming in place who they are ([`super::AccountStore::reverify`]): it
/// completes into a [`Reverified`] for their session.
#[derive(Debug)]
pub struct InPlace {
    session: SessionId,
}

impl InPlace {
    pub(super) const fn new(session: SessionId) -> Self {
        Self { session }
    }
}

impl SignInPurpose for InPlace {}

impl purpose::Complete for InPlace {
    type Done<'t> = Reverified<'t>;

    fn complete(self, held: Held<'_, stage::Mfa>) -> Reverified<'_> {
        let signed_in_at = held.locked_at();
        Reverified {
            held,
            session: self.session,
            signed_in_at,
        }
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

/// A signed-in user confirmed in place who they are: the first factor and, where the account
/// needs one, the second passed under the account's lock in this transaction, for the session it
/// names. The session version did not move, so no session ends.
///
/// Move only this session's sign-in time, in this transaction, with what [`Self::into_parts`]
/// gives: `UPDATE <sessions> SET signed_in_at = <signed_in_at> WHERE id = <session> AND
/// account_id = <account> AND <not revoked>`, and roll back unless exactly one row changed (a
/// session revoked on its own is gone). Only the second-factor step makes one; it can't leave the
/// transaction's callback.
///
/// ```compile_fail,E0277
/// # fn copied<T: Clone>(_: &T) {}
/// # fn reverified(reverified: aster_forge_auth::accounts::Reverified<'_>) {
/// copied(&reverified);
/// # }
/// ```
#[derive(Debug)]
#[must_use = "move the session's sign-in time in this transaction"]
pub struct Reverified<'t> {
    held: Held<'t, stage::Mfa>,
    session: SessionId,
    signed_in_at: DateTime<Utc>,
}

impl<'t> Reverified<'t> {
    /// The account's lock, the session and its new sign-in time (the clock read after the
    /// account's lock), for the product's update of that one session row.
    pub fn into_parts(self) -> (Held<'t, stage::Mfa>, SessionId, DateTime<Utc>) {
        (self.held, self.session, self.signed_in_at)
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

    /// Completes `pending` (a new session or a confirmation in place): a password or a passkey
    /// does. A first factor recorded for a second-factor step
    /// ([`FirstFactor::from_mfa_flow`](super::FirstFactor::from_mfa_flow)) does not: there is no
    /// second factor to pass. Nothing is written either way.
    #[must_use]
    pub fn sign_in<'t, P: SignInPurpose>(
        &self,
        pending: PendingSignIn<'t, stage::Mfa, P>,
    ) -> Option<P::Done<'t>> {
        match pending.factors() {
            Factors::FirstOnly | Factors::Both => Some(pending.complete()),
            Factors::AwaitsSecond => None,
        }
    }
}
