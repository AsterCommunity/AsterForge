//! The product's pre-Forge recovery codes, verified and deleted through
//! [`LegacyRecoveryCodes`] (feature `legacy-recovery-codes`, `AsterDrive` only).

use std::error::Error;
use std::future::Future;
use std::pin::Pin;

use aster_forge_db::transaction::TransactionRef;

use crate::AccountId;

/// The product's error from a [`LegacyRecoveryCodes`] method.
pub type LegacyRecoveryCodesError = Box<dyn Error + Send + Sync + 'static>;

/// The future a [`LegacyRecoveryCodes`] method returns.
pub type LegacyRecoveryCodesFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, LegacyRecoveryCodesError>> + Send + 'a>>;

/// What [`LegacyRecoveryCodes::verify_and_consume_in`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum LegacyRecoveryCodeOutcome {
    /// The code matched one of the account's legacy codes; the hook consumed that row in the
    /// transaction.
    Consumed,
    /// No legacy code matched; nothing was consumed.
    NotMatched,
}

/// The product's legacy recovery codes, checked and deleted while its pre-Forge codes stay valid
/// (feature `legacy-recovery-codes`, `AsterDrive` only).
///
/// TODO(1.0): `AsterDrive`'s Argon2 recovery codes cannot be imported into Forge's SHA-256 table,
/// so the product still verifies them through this hook until 1.0; remove when 1.0 drops the
/// legacy path (the feature, this trait, its calls in the store and their docs) together with
/// `AsterDrive`'s `mfa_recovery_codes` table (#399).
///
/// Forge's own recovery codes come first: [`MfaStore::second_factor_in`](super::MfaStore::second_factor_in)
/// calls [`Self::verify_and_consume_in`] only when none of Forge's matched, after the attempt
/// budget and under the account's and the factor row's locks. Forge still decides the sign-in:
/// [`Consumed`](LegacyRecoveryCodeOutcome::Consumed) completes it as one of Forge's codes would.
///
/// The product installs its hook on the store with
/// [`MfaStore::with_legacy_recovery_codes`](super::MfaStore::with_legacy_recovery_codes). Without
/// one, the hook is never called and Forge's own codes are the only recovery codes.
///
/// Every method runs in Forge's auth transaction: Forge already locked the account and its factor
/// row (the `Mfa` stage of the lock order), so touch only the product's own rows, locking them
/// after those, as the product's other paths do. Returning an error rolls the transaction back.
pub trait LegacyRecoveryCodes: Send + Sync + 'static {
    /// Whether `code` is one of `account`'s legacy recovery codes and, when it is, consumes the
    /// matched row in `txn`.
    ///
    /// Answer [`Consumed`](LegacyRecoveryCodeOutcome::Consumed) only when this call marked the
    /// row used (a conditional update that changed it): two concurrent sign-ins with the same
    /// code consume it at most once. Every other code answers
    /// [`NotMatched`](LegacyRecoveryCodeOutcome::NotMatched), consumed ones included, without
    /// saying which. `code` is the user's input as given.
    fn verify_and_consume_in<'a>(
        &'a self,
        txn: TransactionRef<'a>,
        account: AccountId,
        code: &'a str,
    ) -> LegacyRecoveryCodesFuture<'a, LegacyRecoveryCodeOutcome>;

    /// Deletes every legacy recovery code of `account` in `txn`, answering how many rows it
    /// deleted.
    ///
    /// Forge calls it when it replaces the account's recovery codes
    /// ([`MfaStore::replace_recovery_codes_in`](super::MfaStore::replace_recovery_codes_in)),
    /// when it removes the account's second factors
    /// ([`MfaStore::delete_account_in`](super::MfaStore::delete_account_in): an administrator's
    /// reset and an account's deletion), and when an administrator removes the account's other
    /// ways in ([`AdminChange::TemporaryPassword`](crate::accounts::lifecycle::AdminChange::TemporaryPassword)
    /// with [`OtherWaysIn::Remove`](crate::accounts::lifecycle::OtherWaysIn::Remove)): a user who
    /// regenerates the codes or is reset leaves the legacy path for good.
    fn delete_all_in<'a>(
        &'a self,
        txn: TransactionRef<'a>,
        account: AccountId,
    ) -> LegacyRecoveryCodesFuture<'a, u64>;
}
