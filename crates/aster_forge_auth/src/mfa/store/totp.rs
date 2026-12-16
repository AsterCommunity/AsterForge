//! TOTP in the MFA store: staging a secret ([`TotpEnrollment`]), confirming it, and verifying a
//! code against the account's active secret.

use std::time::Duration;

use aster_forge_crypto::SealedWith;
use aster_forge_db::clock::TxnClock;
use aster_forge_db::lock::LockedOne;
use aster_forge_utils::time::{TimestampProblem, storable};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait as _, Condition, QueryFilter as _};
use zeroize::Zeroizing;

use crate::accounts::Held;
use crate::mfa::budget::SecondFactorBudget;
use crate::mfa::totp::{TotpSecret, matching_step, parse_code, provisioning_uri};
use crate::stage::Mfa;
use crate::{AuthTxn, Precedes};

use super::entity::totp_factor;
use super::error::database;
use super::keys::Slot;
use super::{
    MAX_TOTP_LABEL_BYTES, MfaField, MfaFieldProblem, MfaSecretKeys, MfaStore, MfaStoreError, Now,
    Result, SecondFactorOutcome, TOTP_ENROLLMENT_TTL, admit, ensure_factor, lock_factor,
    logged_outcome, outcome, update_factor,
};

/// A staged TOTP enrolment, to show once: the secret for manual entry and the provisioning URI
/// for a QR code. `Debug` hides both; they are zeroed on drop.
pub struct TotpEnrollment {
    secret_base32: Zeroizing<String>,
    provisioning_uri: Zeroizing<String>,
    expires_at: DateTime<Utc>,
}

impl TotpEnrollment {
    /// The secret as unpadded base32, for manual entry.
    #[must_use]
    pub fn secret_base32(&self) -> &str {
        &self.secret_base32
    }

    /// The `otpauth://totp/` URI, for a QR code.
    #[must_use]
    pub fn provisioning_uri(&self) -> &str {
        &self.provisioning_uri
    }

    /// When the staged secret stops being confirmable.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

impl std::fmt::Debug for TotpEnrollment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TotpEnrollment")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A timestamp derived from a reading (an enrolment's expiry) as stored, or
/// [`MfaStoreError::Clock`] past [`LATEST_STORABLE`](aster_forge_utils::time::LATEST_STORABLE).
fn stored_after(now: DateTime<Utc>, lifetime: Duration) -> Result<DateTime<Utc>> {
    let at = chrono::TimeDelta::from_std(lifetime)
        .ok()
        .and_then(|lifetime| now.checked_add_signed(lifetime))
        .ok_or(MfaStoreError::Clock(TimestampProblem::AfterYear9999))?;
    storable(at).map_err(MfaStoreError::Clock)
}

fn check_label(field: MfaField, label: &str) -> Result<()> {
    let problem = if label.is_empty() {
        Some(MfaFieldProblem::Empty)
    } else if label.contains(':') {
        Some(MfaFieldProblem::ContainsColon)
    } else if label.len() > MAX_TOTP_LABEL_BYTES {
        Some(MfaFieldProblem::TooLong {
            max_bytes: MAX_TOTP_LABEL_BYTES,
        })
    } else {
        None
    };
    problem.map_or(Ok(()), |problem| {
        Err(MfaStoreError::InvalidEntry { field, problem })
    })
}

impl MfaStore {
    /// Stages a new TOTP secret for the account, confirmable for [`TOTP_ENROLLMENT_TTL`] with
    /// [`Self::confirm_totp_in`]. A secret staged earlier is replaced; an active secret keeps
    /// working until the new one is confirmed. `issuer` (the product or site) and
    /// `account_label` (what the user recognizes, such as a username) label the
    /// authenticator entry.
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::InvalidEntry`] for an empty label, one with a colon or one over
    /// [`MAX_TOTP_LABEL_BYTES`], checked before anything is read; [`MfaStoreError::Clock`],
    /// [`MfaStoreError::Sealing`] and [`MfaStoreError::Database`].
    pub async fn stage_totp_in<S: Precedes<Mfa>>(
        &self,
        held: Held<'_, S>,
        issuer: &str,
        account_label: &str,
    ) -> Result<TotpEnrollment> {
        Self::stage_totp_row(held, &self.keys, &self.clock, issuer, account_label).await
    }

    /// [`Self::stage_totp_in`] with the store's clock as a [`TxnClock`]: it reads only after
    /// the factor row's lock, with its witness (#852).
    pub(in crate::mfa) async fn stage_totp_row<S: Precedes<Mfa>>(
        held: Held<'_, S>,
        keys: &MfaSecretKeys,
        clock: &TxnClock,
        issuer: &str,
        account_label: &str,
    ) -> Result<TotpEnrollment> {
        check_label(MfaField::Issuer, issuer)?;
        check_label(MfaField::AccountLabel, account_label)?;
        let held = held.advance::<Mfa>();
        let txn = held.auth();
        let account = txn.account();
        let db = &txn.transaction();
        let factor = ensure_factor(db, account).await?;
        let now = Now::read(clock, &factor)?;
        let secret = TotpSecret::generate();
        let envelope = keys.seal(account, Slot::Pending, &secret)?;
        let expires_at = stored_after(now.at, TOTP_ENROLLMENT_TTL)?;
        update_factor(account)
            .col_expr(
                totp_factor::Column::PendingEnvelope,
                Expr::value(Some(envelope)),
            )
            .col_expr(
                totp_factor::Column::PendingExpiresAt,
                Expr::value(Some(expires_at)),
            )
            .col_expr(totp_factor::Column::UpdatedAt, Expr::value(now.at))
            .exec(db)
            .await
            .map_err(database)?;
        let enrollment = TotpEnrollment {
            secret_base32: secret.to_base32(),
            provisioning_uri: provisioning_uri(&secret, issuer, account_label),
            expires_at,
        };
        Ok(enrollment)
    }

    /// Confirms the staged secret with a code from the authenticator: on
    /// [`SecondFactorOutcome::Accepted`] it becomes the active secret (replacing any earlier
    /// one) and the confirming step its last accepted step. A missing or expired staged secret
    /// (expired exactly [`TOTP_ENROLLMENT_TTL`] after staging) is
    /// [`SecondFactorOutcome::Rejected`].
    ///
    /// The account's lock comes back with the outcome, at the `Mfa` stage: after an accepted code
    /// the product replaces the recovery codes in the same transaction
    /// ([`Self::replace_recovery_codes_in`] takes it).
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Budget`] when the budget gave no decision (nothing verified),
    /// [`MfaStoreError::SecretUnreadable`], [`MfaStoreError::Clock`] and
    /// [`MfaStoreError::Database`]. The attempt stays counted; return the error from the
    /// transaction callback so the transaction rolls back.
    pub async fn confirm_totp_in<'t, S: Precedes<Mfa>>(
        &self,
        held: Held<'t, S>,
        budget: &SecondFactorBudget,
        code: &str,
    ) -> Result<(Held<'t, Mfa>, SecondFactorOutcome)> {
        Self::confirm_totp_row(held, &self.keys, &self.clock, budget, code).await
    }

    /// [`Self::confirm_totp_in`] with the store's clock as a [`TxnClock`]: it reads only after
    /// the factor row's lock, with its witness (#852).
    pub(in crate::mfa) async fn confirm_totp_row<'t, S: Precedes<Mfa>>(
        held: Held<'t, S>,
        keys: &MfaSecretKeys,
        clock: &TxnClock,
        budget: &SecondFactorBudget,
        code: &str,
    ) -> Result<(Held<'t, Mfa>, SecondFactorOutcome)> {
        let held = held.advance::<Mfa>();
        let txn = held.auth();
        let account_id = txn.account().get();
        let checked = async {
            let account = txn.account();
            if let Some(limited) = admit(budget, account).await? {
                return Ok(limited);
            }
            let Some(code) = parse_code(code) else {
                return Ok(SecondFactorOutcome::Rejected);
            };
            let db = &txn.transaction();
            let LockedOne::Found(row) = lock_factor(db, account).await? else {
                return Ok(SecondFactorOutcome::Rejected);
            };
            let now = Now::read(clock, &row)?;
            let row = row.into_row();
            let (Some(pending), Some(expires_at)) =
                (row.pending_envelope.clone(), row.pending_expires_at)
            else {
                return Ok(SecondFactorOutcome::Rejected);
            };
            if expires_at <= now.at {
                return Ok(SecondFactorOutcome::Rejected);
            }
            let (secret, _) = keys.open(account, Slot::Pending, &pending)?;
            let Some(step) = matching_step(&secret, &code[..], now.unix) else {
                return Ok(SecondFactorOutcome::Rejected);
            };
            let active = keys.seal(account, Slot::Active, &secret)?;
            let updated = update_factor(account)
                .col_expr(
                    totp_factor::Column::SecretEnvelope,
                    Expr::value(Some(active)),
                )
                .col_expr(totp_factor::Column::EnabledAt, Expr::value(Some(now.at)))
                .col_expr(totp_factor::Column::LastUsedStep, Expr::value(Some(step)))
                .col_expr(
                    totp_factor::Column::PendingEnvelope,
                    Expr::value(Option::<String>::None),
                )
                .col_expr(
                    totp_factor::Column::PendingExpiresAt,
                    Expr::value(Option::<DateTime<Utc>>::None),
                )
                .col_expr(totp_factor::Column::UpdatedAt, Expr::value(now.at))
                .filter(totp_factor::Column::PendingEnvelope.eq(pending))
                .exec(db)
                .await
                .map_err(database)?;
            Ok(outcome(updated.rows_affected))
        }
        .await;
        let outcome = logged_outcome("confirm_totp", account_id, checked)?;
        Ok((held, outcome))
    }

    /// Checks a TOTP code against the account's active secret and spends its step.
    ///
    /// One attempt of `budget` is taken first. The code may belong to the current step or one
    /// step either side (whitespace inside it is ignored); it is accepted only if its step is
    /// later than the last accepted one, which it then becomes: the same code, or any code of
    /// the same or an earlier step, never verifies again. When the code matches two steps of the
    /// window, the later one is spent.
    ///
    /// Residual risk, accepted: when the code matches only the earlier of two steps that share six
    /// digits, and the later one is outside the window, that earlier step is spent; once the window
    /// reaches the later step, the same digits are accepted for it. Telling those digits apart from a
    /// correct guess for the later step is impossible, and they are exactly as likely (one in a
    /// million per attempt), so this is a guess, not a replay; the attempt budget bounds guesses.
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Budget`] when the budget gave no decision (nothing verified),
    /// [`MfaStoreError::SecretUnreadable`], [`MfaStoreError::Clock`] and
    /// [`MfaStoreError::Database`]. The attempt stays counted; return the error from the
    /// transaction callback so the transaction rolls back.
    pub(crate) fn verify_totp_in(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        budget: &SecondFactorBudget,
        code: &str,
    ) -> impl Future<Output = Result<SecondFactorOutcome>> {
        Self::verify_totp_row(txn, &self.keys, &self.clock, budget, code)
    }

    /// [`Self::verify_totp_in`] with the store's clock as a [`TxnClock`]: it reads only after
    /// the factor row's lock, with its witness (#852).
    pub(in crate::mfa) async fn verify_totp_row(
        txn: &AuthTxn<'_, Mfa>,
        keys: &MfaSecretKeys,
        clock: &TxnClock,
        budget: &SecondFactorBudget,
        code: &str,
    ) -> Result<SecondFactorOutcome> {
        let account_id = txn.account().get();
        let checked = async {
            let account = txn.account();
            if let Some(limited) = admit(budget, account).await? {
                return Ok(limited);
            }
            let Some(code) = parse_code(code) else {
                return Ok(SecondFactorOutcome::Rejected);
            };
            let db = &txn.transaction();
            let LockedOne::Found(row) = lock_factor(db, account).await? else {
                return Ok(SecondFactorOutcome::Rejected);
            };
            let Some(envelope) = row.secret_envelope.clone() else {
                return Ok(SecondFactorOutcome::Rejected);
            };
            let envelope = envelope.as_str();
            let now = Now::read(clock, &row)?;
            let (secret, sealed_with) = keys.open(account, Slot::Active, envelope)?;
            let Some(step) = matching_step(&secret, &code[..], now.unix) else {
                return Ok(SecondFactorOutcome::Rejected);
            };
            aster_forge_db::pause_point!("mfa_totp.verify.matched");
            let mut update = update_factor(account)
                .col_expr(totp_factor::Column::LastUsedStep, Expr::value(Some(step)))
                .col_expr(totp_factor::Column::UpdatedAt, Expr::value(now.at));
            if sealed_with == SealedWith::Previous {
                // Opened with the previous key: seal it again with the current one.
                let resealed = keys.seal(account, Slot::Active, &secret)?;
                update = update.col_expr(
                    totp_factor::Column::SecretEnvelope,
                    Expr::value(Some(resealed)),
                );
            }
            // Bound to the secret read under the lock: a code of a replaced secret never spends a step
            // of the new one, even if the row changed between the read and this update.
            let updated = update
                .filter(totp_factor::Column::SecretEnvelope.eq(envelope))
                .filter(
                    Condition::any()
                        .add(totp_factor::Column::LastUsedStep.is_null())
                        .add(totp_factor::Column::LastUsedStep.lt(step)),
                )
                .exec(db)
                .await
                .map_err(database)?;
            Ok(outcome(updated.rows_affected))
        }
        .await;
        logged_outcome("verify_totp", account_id, checked)
    }
}
