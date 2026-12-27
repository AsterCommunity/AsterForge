//! The MFA tables and their store ([`MfaStore`]): the factor row lock and what every operation
//! shares here; TOTP in `totp`, recovery codes in `recovery`, the sealing keys in `keys`, the
//! errors in `error`.

use std::time::Duration;

use aster_forge_db::clock::{Clock, TxnClock};
use aster_forge_db::lock::{self, KeyOrdered, Locked, LockedOne, LockingSelect as _};
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Asterisk, Expr, Func, Query};
use sea_orm::{
    ColumnTrait as _, ConnectionTrait as _, DatabaseConnection, DbErr, EntityTrait as _,
    QueryFilter as _, UpdateMany,
};

use super::budget::{Admission, SecondFactorBudget};
use crate::stage::Mfa;
use crate::{AccountId, AuthTxn};

#[cfg(feature = "migrations")]
pub(super) mod adopt;
pub(crate) mod entity;
mod error;
mod keys;
mod recovery;
mod totp;

use error::database;

pub use error::EmailCodeError;
pub(crate) use error::Result;
pub use error::{MfaField, MfaFieldProblem, MfaStoreError};
pub use keys::MfaSecretKeys;
pub use totp::TotpEnrollment;

use entity::{recovery_code, totp_factor};

/// The MFA domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.auth.mfa/<entry>`) and [`MfaStore`]'s `ForgeStore::DOMAIN`. Its own
/// domain, apart from the auth tokens and cooldowns (`com.astercosm.forge.auth`), so a product
/// that does not use MFA extends nothing and gets no MFA table.
pub const MFA_DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.auth.mfa");

/// How long a staged TOTP secret can be confirmed: it expires exactly 300 seconds after
/// [`MfaStore::stage_totp_in`].
pub const TOTP_ENROLLMENT_TTL: Duration = Duration::from_mins(5);

/// Longest issuer or account label of a provisioning URI, in bytes.
pub const MAX_TOTP_LABEL_BYTES: usize = 255;

/// The result of a second-factor check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum SecondFactorOutcome {
    /// The code was valid and is now spent.
    Accepted,
    /// Malformed, wrong, replayed, already used, expired, or there is no factor: one answer for
    /// all, so the answer reveals nothing. The attempt counted toward the budget.
    Rejected,
    /// The account's budget is spent: nothing was verified and the store was not touched.
    /// Answer `429` with `Retry-After`.
    Limited {
        /// Time until the budget admits the next attempt.
        retry_after: Duration,
    },
}

impl SecondFactorOutcome {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Limited { .. } => "limited",
        }
    }
}

/// An account's second factors, for a status page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MfaStatus {
    /// When the active TOTP secret was confirmed; `None` without one.
    pub totp_enabled_at: Option<DateTime<Utc>>,
    /// Whether a staged enrolment exists (it may have expired).
    pub totp_enrollment_staged: bool,
    /// Unused recovery codes.
    pub recovery_codes_remaining: u64,
}

/// What [`MfaStore::delete_account_in`] removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MfaRemoval {
    /// Whether an active TOTP secret or a staged enrolment was removed.
    pub totp_factor: bool,
    /// Recovery codes removed, used or not.
    pub recovery_codes: u64,
    /// Legacy recovery codes removed through the product's hook (feature
    /// `legacy-recovery-codes`).
    #[cfg(feature = "legacy-recovery-codes")]
    pub legacy_recovery_codes: u64,
}

/// The `aster_forge_auth_totp_factors` and `aster_forge_auth_recovery_codes` tables (features
/// `mfa`).
///
/// - **TOTP** (RFC 6238: HMAC-SHA1, six digits, 30-second steps, 20-byte secrets): a code of
///   the current step or one step either side is accepted, and only if its step is later than the
///   last accepted step of the account. An accepted code spends its step: that step and every
///   earlier one never verify again, even concurrently. The step is spent by one conditional
///   update (no step spent yet, or `last_used_step` below the code's step), and only the update
///   that changed the row accepts. The guarantee is about spent steps, not digits: the same six
///   digits may still be accepted for a later step that enters the window afterwards (see
///   the sign-in's code check, `MfaStore::second_factor_in`). A code matching two steps of the window spends the later one.
///   Secrets are sealed with the product's master key (context
///   `com.astercosm.forge.auth.mfa/totp-secret/v1`) and bound to the account and to the active or
///   pending slot.
/// - **Enrolment** stages a secret next to the active one, confirmable for
///   [`TOTP_ENROLLMENT_TTL`]; the confirming step becomes the last accepted step, so that step and
///   earlier ones cannot pass at login. Re-enrolling leaves the active secret working until the new one is
///   confirmed.
/// - **Recovery codes** (80 random bits each) are stored as hashes and consumed by one
///   conditional update: a code is used at most once, even concurrently, and never for another
///   account.
/// - **Budget**: every check takes one attempt of a [`SecondFactorBudget`] before any MFA
///   store operation (the product's own locks in the same transaction come earlier); an attempt
///   over the budget never touches the MFA tables. The attempt is not part of the transaction,
///   so a rollback does not return it.
///
/// Every write takes an [`AuthTxn`] at the `Mfa` stage of the lock order (account → flow →
/// **mfa** → cooldown → token → identity) and runs in the transaction of the product's
/// transaction of an [`AuthConnection`](crate::AuthConnection), so the product's flow and the
/// spent code commit together, and an error the callback returns rolls both back. The clock is
/// read after the MFA row lock, and one reading is used for the step and every timestamp of the
/// operation. The lock is the account's factor row: a write that needs the time and finds no row
/// inserts an empty one first (ensure-and-lock), so the store holds the product's clock as an
/// [`aster_forge_db::clock::Clock`], which reads only with a lock witness (#286). An account
/// that only ever had recovery codes therefore has a factor row with neither secret nor
/// enrolment.
///
/// It is a `ForgeStore` of the MFA domain: built only from a `ForgeReady` whose verified set
/// contains both tables (`mfa::migrations()` extended). Every `*_in` call must get an
/// [`AuthTxn`] from a transaction on that same database (any connection or pool to it): the
/// writes go to the transaction's database while [`MfaStore::status`] reads the verified one, so
/// a transaction on another database, even one migrated the same way, writes where `status`
/// never looks, and nothing reports it.
///
/// A code is checked only in the sign-in's (or reverify's) second-factor step,
/// [`MfaStore::second_factor_in`]: the checks it runs are not public.
///
/// ```compile_fail,E0624
/// let _ = aster_forge_auth::mfa::MfaStore::verify_totp_in;
/// ```
#[derive(Clone)]
pub struct MfaStore {
    db: DatabaseConnection,
    clock: Clock,
    keys: MfaSecretKeys,
    legacy: LegacyHook,
}

impl std::fmt::Debug for MfaStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("MfaStore").finish_non_exhaustive()
    }
}

impl ForgeStore for MfaStore {
    const DOMAIN: ReverseDns = MFA_DOMAIN;
    type Config = MfaSecretKeys;

    fn tables() -> Vec<TableSpec> {
        vec![
            TableSpec::of::<totp_factor::Entity>(),
            TableSpec::of::<recovery_code::Entity>(),
        ]
    }

    fn assemble(proof: Verified<Self>, keys: MfaSecretKeys) -> Self {
        let (db, clock) = proof.into_parts();
        Self {
            db,
            clock,
            keys,
            legacy: LegacyHook::default(),
        }
    }
}

/// The product's [`LegacyRecoveryCodes`](super::LegacyRecoveryCodes) hook (feature
/// `legacy-recovery-codes`), when the product installed one; empty in every other build.
#[derive(Clone, Default)]
pub(super) struct LegacyHook {
    #[cfg(feature = "legacy-recovery-codes")]
    hook: Option<std::sync::Arc<dyn super::LegacyRecoveryCodes>>,
}

impl LegacyHook {
    /// Whether `code` was one of `account`'s legacy recovery codes; the matched row is consumed
    /// in `txn`. `false` without a hook.
    pub(super) async fn consume(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        account: AccountId,
        code: &str,
    ) -> Result<bool> {
        #[cfg(feature = "legacy-recovery-codes")]
        if let Some(hook) = &self.hook {
            return Ok(hook
                .verify_and_consume_in(txn.transaction(), account, code)
                .await?
                == super::LegacyRecoveryCodeOutcome::Consumed);
        }
        #[cfg(not(feature = "legacy-recovery-codes"))]
        let _ = (txn, account, code);
        Ok(false)
    }

    /// Deletes every legacy recovery code of `account` in `txn`, answering how many rows went;
    /// zero without a hook.
    pub(super) async fn delete_all(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        account: AccountId,
    ) -> Result<u64> {
        #[cfg(feature = "legacy-recovery-codes")]
        if let Some(hook) = &self.hook {
            return Ok(hook.delete_all_in(txn.transaction(), account).await?);
        }
        #[cfg(not(feature = "legacy-recovery-codes"))]
        let _ = (txn, account);
        Ok(0)
    }
}

#[cfg(feature = "legacy-recovery-codes")]
impl MfaStore {
    /// Installs the product's [`LegacyRecoveryCodes`](super::LegacyRecoveryCodes) hook: its
    /// pre-Forge recovery codes stay accepted when none of Forge's matches, and replacing the
    /// codes or removing the factors deletes them.
    ///
    /// TODO(1.0): `AsterDrive`'s legacy recovery codes are verified through this hook until 1.0;
    /// remove when the legacy path goes (#399).
    #[must_use]
    pub fn with_legacy_recovery_codes(mut self, legacy: impl super::LegacyRecoveryCodes) -> Self {
        self.legacy = LegacyHook {
            hook: Some(std::sync::Arc::new(legacy)),
        };
        self
    }

    /// Deletes the account's legacy recovery codes in `txn`: an administrator's batch removing
    /// the account's other ways in calls it at the `Mfa` stage.
    pub(crate) async fn delete_legacy_recovery_codes_in(
        &self,
        txn: &AuthTxn<'_, Mfa>,
    ) -> Result<()> {
        self.legacy
            .delete_all(txn, txn.account())
            .await
            .map(|_removed| ())
    }
}

/// One clock reading: the instant (microseconds, as stored) and its whole Unix seconds, which
/// the TOTP step counts.
#[derive(Clone, Copy)]
struct Now {
    unix: i64,
    at: DateTime<Utc>,
}

impl Now {
    /// The reading after the lock `held`, or [`MfaStoreError::Clock`].
    fn read(clock: &TxnClock, held: &impl lock::Held) -> Result<Self> {
        let at = clock.now(held).map_err(MfaStoreError::Clock)?;
        Ok(Self {
            unix: at.timestamp(),
            at,
        })
    }
}

/// Locks the account's factor row (the `Mfa` stage's lock), if there is one.
pub(crate) async fn lock_factor(
    db: &impl InTransaction,
    account: AccountId,
) -> Result<LockedOne<'_, totp_factor::Model>> {
    totp_factor::Entity::find_by_id(account.get())
        .one_for_update(db)
        .await
        .map_err(database)
}

/// Whether `account` has an active TOTP, by a plain read in the transaction that holds the
/// account's lock: every write of a factor row's secret while the product runs holds that lock
/// too (the `Mfa` stage comes after it), so the answer can't change before the transaction ends.
/// `TotpImport` writes without it, as a product migration before the service starts. For a check made at
/// the account's stage, before its writes (the password change, #861).
pub(crate) async fn totp_active_in(
    txn: &impl sea_orm::ConnectionTrait,
    account: AccountId,
) -> Result<bool> {
    Ok(totp_factor::Entity::find_by_id(account.get())
        .one(txn)
        .await
        .map_err(database)?
        .is_some_and(|row| row.secret_envelope.is_some()))
}

/// The `UPDATE` of the factor row of `account`, by its full primary key, to which a caller adds
/// its columns and any fence. #543's one-row exemption: every caller runs it in its auth
/// transaction on the row [`lock_factor`] or [`ensure_factor`] locked (the `Mfa` stage's lock), so
/// it locks no other row.
fn update_factor(account: AccountId) -> UpdateMany<totp_factor::Entity> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: the factor row by its full primary key, under the row lock `lock_factor` or `ensure_factor` took"
    )]
    let update = totp_factor::Entity::update_many();
    update.filter(totp_factor::Column::AccountId.eq(account.get()))
}

/// Locks the account's factor row, inserting an empty one (no secret, no enrolment, updated at
/// the epoch) when there is none: the lock of a write that needs the time either way.
async fn ensure_factor(
    db: &impl InTransaction,
    account: AccountId,
) -> Result<Locked<'_, totp_factor::Model>> {
    let placeholder = totp_factor::Model {
        account_id: account.get(),
        secret_envelope: None,
        enabled_at: None,
        last_used_step: None,
        pending_envelope: None,
        pending_expires_at: None,
        updated_at: DateTime::UNIX_EPOCH,
    };
    lock::ensure_locked(db, placeholder)
        .await
        .map_err(MfaStoreError::from)
}

impl MfaStore {
    /// Removes every second factor of the account: its TOTP secret, any staged enrolment and
    /// every recovery code. For account deletion and for an administrator's reset; the product
    /// decides who may do either. With feature `legacy-recovery-codes` and a product hook
    /// installed, the account's legacy recovery codes are deleted in the same transaction too.
    ///
    /// It runs several statements in the auth transaction: the factor row's lock, the TOTP row by
    /// its key, then the recovery codes one key at a time (#543). On an error, return it from the
    /// transaction callback so the transaction rolls back: committing after an early statement
    /// could remove the TOTP secret and keep the recovery codes. Cancelling the whole transaction call rolls back too, but cancelling only
    /// this method's future inside the callback (a `timeout` around it, say) does not end the
    /// transaction: return that timeout from the callback as an error, never swallow it and return
    /// `Ok`. Report the reset only after
    /// the transaction call returned `Ok` (committed).
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Database`].
    pub async fn delete_account_in(&self, txn: &AuthTxn<'_, Mfa>) -> Result<MfaRemoval> {
        let account = txn.account();
        let db = &txn.transaction();
        // A factor row can be empty (an account that only had recovery codes): what counts is
        // what the row held.
        let totp_factor = match lock_factor(db, account).await? {
            LockedOne::Found(row) => {
                row.secret_envelope.is_some() || row.pending_envelope.is_some()
            }
            LockedOne::Absent => false,
        };
        // The factor row by its key, then the account's codes one key at a time in key order, as a
        // replacement deletes them (#543): neither statement locks another account's rows.
        KeyOrdered::rows(totp_factor::Entity::find_by_id(account.get()))
            .delete(db)
            .await
            .map_err(database)?;
        let recovery_codes = KeyOrdered::rows(
            recovery_code::Entity::find()
                .filter(recovery_code::Column::AccountId.eq(account.get())),
        )
        .delete(db)
        .await
        .map_err(database)?;
        #[cfg(feature = "legacy-recovery-codes")]
        let legacy_recovery_codes = self.legacy.delete_all(txn, account).await?;
        #[cfg(not(feature = "legacy-recovery-codes"))]
        self.legacy.delete_all(txn, account).await?;
        Ok(MfaRemoval {
            totp_factor,
            recovery_codes,
            #[cfg(feature = "legacy-recovery-codes")]
            legacy_recovery_codes,
        })
    }

    /// The account's second factors, read outside any transaction in one statement, so the
    /// TOTP fields and the recovery code count come from one snapshot (recovery codes are
    /// counted with or without a TOTP row).
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Database`].
    pub async fn status(&self, account: AccountId) -> Result<MfaStatus> {
        let id = account.get();
        let enabled_at = Query::select()
            .column(totp_factor::Column::EnabledAt)
            .from(totp_factor::Entity)
            .and_where(totp_factor::Column::AccountId.eq(id))
            .and_where(totp_factor::Column::SecretEnvelope.is_not_null())
            .to_owned();
        let staged = Query::select()
            .expr(Func::count(Expr::col(Asterisk)))
            .from(totp_factor::Entity)
            .and_where(totp_factor::Column::AccountId.eq(id))
            .and_where(totp_factor::Column::PendingEnvelope.is_not_null())
            .to_owned();
        let remaining = Query::select()
            .expr(Func::count(Expr::col(Asterisk)))
            .from(recovery_code::Entity)
            .and_where(recovery_code::Column::AccountId.eq(id))
            .and_where(recovery_code::Column::UsedAt.is_null())
            .to_owned();
        let statement = Query::select()
            .expr(Expr::SubQuery(None, Box::new(enabled_at.into())))
            .expr(Expr::SubQuery(None, Box::new(staged.into())))
            .expr(Expr::SubQuery(None, Box::new(remaining.into())))
            .to_owned();
        let row = self
            .db
            .query_one(&statement)
            .await
            .map_err(database)?
            .ok_or_else(|| {
                database(DbErr::Custom("the MFA status query returned no row".into()))
            })?;
        let staged: i64 = row.try_get_by_index(1).map_err(database)?;
        let remaining: i64 = row.try_get_by_index(2).map_err(database)?;
        Ok(MfaStatus {
            totp_enabled_at: row.try_get_by_index(0).map_err(database)?,
            totp_enrollment_staged: staged > 0,
            recovery_codes_remaining: u64::try_from(remaining).map_err(|error| {
                database(DbErr::Custom(format!(
                    "a negative recovery code count: {error}"
                )))
            })?,
        })
    }
}

/// Takes one budget attempt: `Some` with the outcome to return when it was not admitted.
pub(crate) async fn admit(
    budget: &SecondFactorBudget,
    account: AccountId,
) -> Result<Option<SecondFactorOutcome>> {
    match budget.admit(account).await.map_err(MfaStoreError::Budget)? {
        Admission::Admitted => Ok(None),
        Admission::Limited { retry_after } => {
            Ok(Some(SecondFactorOutcome::Limited { retry_after }))
        }
    }
}

/// Logs a second-factor check at DEBUG (`operation`, `account_id`, `outcome`, `retry_after_ms`
/// when limited), never the code; errors are returned to the caller.
fn logged_outcome(
    operation: &'static str,
    account_id: i64,
    outcome: Result<SecondFactorOutcome>,
) -> Result<SecondFactorOutcome> {
    match &outcome {
        Ok(SecondFactorOutcome::Limited { retry_after }) => aster_forge_logging::debug!(
            operation,
            account_id,
            outcome = "limited",
            retry_after_ms =
                aster_forge_utils::numbers::duration_to_u64_millis_saturating(*retry_after),
            "second factor checked"
        ),
        Ok(checked) => aster_forge_logging::debug!(
            operation,
            account_id,
            outcome = checked.as_str(),
            "second factor checked"
        ),
        Err(_) => {}
    }
    outcome
}

/// Exactly one row changed: the conditional update won.
const fn outcome(rows_affected: u64) -> SecondFactorOutcome {
    if rows_affected == 1 {
        SecondFactorOutcome::Accepted
    } else {
        SecondFactorOutcome::Rejected
    }
}
