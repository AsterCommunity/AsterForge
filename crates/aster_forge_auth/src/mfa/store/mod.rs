//! The MFA tables and their store.

use std::time::Duration;

use aster_forge_crypto::{CryptoError, MasterKey, SecretContext, SecretSealer};
use aster_forge_db::DbError;
use aster_forge_db::lock::LockingSelect as _;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Asterisk, Expr, Func, Query};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, Condition, ConnectionTrait, DatabaseConnection, DbErr,
    EntityTrait as _, QueryFilter as _, Set,
};
use zeroize::Zeroizing;

use super::budget::{Admission, SecondFactorBudget, SecondFactorBudgetError};
use super::recovery::{MAX_RECOVERY_CODES, RecoveryCodeHash, RecoveryCodes};
use super::totp::{TotpSecret, TotpStep, matching_step, parse_code, provisioning_uri};
use crate::account::stage::Mfa;
use crate::{AccountId, AuthTxn, Clock};

pub(crate) mod entity;

use entity::{recovery_code, totp_factor};

/// The MFA domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.auth.mfa/<entry>`) and [`MfaStore`]'s `ForgeStore::DOMAIN`. Its own
/// domain, apart from the auth tokens and cooldowns (`com.astercosm.forge.auth`), so a product
/// that does not use MFA extends nothing and gets no MFA table.
pub const MFA_DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.auth.mfa");

/// How long a staged TOTP secret can be confirmed: it expires exactly 300 seconds after
/// [`MfaStore::stage_totp_in`].
pub const TOTP_ENROLLMENT_TTL: Duration = Duration::from_mins(5);

/// The sealing purpose of TOTP secrets; a persistence contract.
const SECRET_CONTEXT: SecretContext =
    SecretContext::new("com.astercosm.forge.auth.mfa/totp-secret/v1");

/// The earliest timestamp every backend stores, in microseconds since the epoch:
/// 1000-01-01T00:00:00Z, where `MySQL`'s `datetime(6)` starts.
const STORED_MIN_MICROS: i64 = -30_610_224_000_000_000;
/// The latest timestamp every backend stores, in microseconds since the epoch:
/// 9999-12-31T23:59:59.499999Z, the end of `MySQL`'s documented `DATETIME` range
/// (<https://dev.mysql.com/doc/refman/8.4/en/datetime.html>). One bound for every backend, the
/// strictest documented one: `MySQL` 8.4.13 does read back `.999999`, but nothing documents it.
const STORED_MAX_MICROS: i64 = 253_402_300_799_499_999;

/// Longest issuer or account label of a provisioning URI, in bytes.
pub const MAX_TOTP_LABEL_BYTES: usize = 255;

/// The keys TOTP secrets are sealed with: the current master key, and optionally the previous
/// one during a key rotation (secrets it opens are sealed again with the current key when next
/// accepted).
#[derive(Clone)]
pub struct MfaSecretKeys {
    sealer: SecretSealer,
}

impl MfaSecretKeys {
    /// Seals with `current`.
    #[must_use]
    pub fn new(current: MasterKey) -> Self {
        Self {
            sealer: SecretSealer::new(SECRET_CONTEXT, current),
        }
    }

    /// Also opens secrets sealed with `previous`.
    #[must_use]
    pub fn with_previous(self, previous: MasterKey) -> Self {
        Self {
            sealer: self.sealer.with_previous(previous),
        }
    }
}

impl std::fmt::Debug for MfaSecretKeys {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("MfaSecretKeys(..)")
    }
}

/// The value an [`MfaStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum MfaField {
    /// The provisioning URI's issuer label.
    Issuer,
    /// The provisioning URI's account label.
    AccountLabel,
    /// The number of recovery codes to generate.
    RecoveryCodeCount,
    /// A TOTP secret adopted from a product's own table.
    AdoptedSecret,
    /// When an adopted TOTP secret was enabled.
    AdoptedEnabledAt,
    /// The latest step the product accepted for an adopted TOTP secret.
    AdoptedLastUsedStep,
}

impl std::fmt::Display for MfaField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Issuer => "TOTP issuer label",
            Self::AccountLabel => "TOTP account label",
            Self::RecoveryCodeCount => "recovery code count",
            Self::AdoptedSecret => "adopted TOTP secret",
            Self::AdoptedEnabledAt => "adopted TOTP enabled-at time",
            Self::AdoptedLastUsedStep => "adopted TOTP last used step",
        })
    }
}

/// Why an [`MfaField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum MfaFieldProblem {
    /// The value is empty.
    Empty,
    /// The label contains a colon, which the Key URI Format reserves as the label separator.
    ContainsColon,
    /// The value is longer than allowed.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The timestamp lies outside 1000-01-01T00:00:00 to 9999-12-31T23:59:59.499999 (UTC), the
    /// range every backend stores.
    OutsideStoredRange,
    /// The TOTP step lies after the latest step a code can be accepted for now (the current
    /// step plus [`super::TOTP_SKEW_STEPS`]).
    AfterTheWindow,
    /// The number is outside the allowed range.
    OutOfRange {
        /// The smallest allowed value.
        min: usize,
        /// The largest allowed value.
        max: usize,
    },
}

impl std::fmt::Display for MfaFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::ContainsColon => formatter.write_str("must not contain a colon"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::OutOfRange { min, max } => write!(formatter, "must be between {min} and {max}"),
            Self::OutsideStoredRange => formatter.write_str(
                "must lie between 1000-01-01T00:00:00 and 9999-12-31T23:59:59.499999 (UTC)",
            ),
            Self::AfterTheWindow => {
                formatter.write_str("must not lie after the current TOTP acceptance window")
            }
        }
    }
}

/// Errors of [`MfaStore`]. `Display` never shows secrets, codes or driver text: the sources
/// carry the details.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MfaStoreError {
    /// A request value was refused; nothing was written.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: MfaField,
        /// Why it was refused.
        problem: MfaFieldProblem,
    },
    /// A stored TOTP secret did not open (another key, a damaged envelope, or an envelope moved
    /// to another account or slot) or is not a valid secret.
    #[error("a stored TOTP secret could not be opened")]
    SecretUnreadable(#[source] Option<CryptoError>),
    /// Sealing a new TOTP secret failed.
    #[error("a TOTP secret could not be sealed")]
    Sealing(#[source] CryptoError),
    /// The clock failed or reads before the epoch or after 9999-12-31, the last time every
    /// backend stores; or a timestamp derived from it (an enrolment's expiry) would pass that.
    #[error("the clock is outside the range MFA can use")]
    Clock,
    /// The second-factor budget gave no decision; nothing was verified.
    #[error("the second-factor budget gave no decision")]
    Budget(#[source] SecondFactorBudgetError),
    /// A database operation failed. The [`DbError`] (its `source()`) carries Forge's
    /// classification.
    #[error("the MFA database operation failed")]
    Database(#[from] DbError),
}

type Result<T> = std::result::Result<T, MfaStoreError>;

fn database(error: sea_orm::DbErr) -> MfaStoreError {
    MfaStoreError::Database(DbError::from(error))
}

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
    /// Whether a TOTP factor or enrolment row was removed.
    pub totp_factor: bool,
    /// Recovery codes removed, used or not.
    pub recovery_codes: u64,
}

/// The two slots a sealed secret is bound to, part of its AAD.
#[derive(Clone, Copy)]
enum Slot {
    Active,
    Pending,
}

fn aad(account: AccountId, slot: Slot) -> String {
    let slot = match slot {
        Slot::Active => "active",
        Slot::Pending => "pending",
    };
    format!("totp:{account}:{slot}")
}

/// The `aster_forge_auth_totp_factors` and `aster_forge_auth_recovery_codes` tables (features
/// `mfa` and `store`).
///
/// - **TOTP** (RFC 6238: HMAC-SHA1, six digits, 30-second steps, 20-byte secrets): a code of
///   the current step or one step either side is accepted, and only if its step is later than the
///   last accepted step of the account. An accepted code spends its step: that step and every
///   earlier one never verify again, even concurrently. The step is spent by one conditional
///   update (no step spent yet, or `last_used_step` below the code's step), and only the update
///   that changed the row accepts. The guarantee is about spent steps, not digits: the same six
///   digits may still be accepted for a later step that enters the window afterwards (see
///   [`MfaStore::verify_totp_in`]). A code matching two steps of the window spends the later one.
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
/// [`with_auth_transaction`](crate::with_auth_transaction) call, so the product's flow and the
/// spent code commit together, and an error the callback returns rolls both back. The clock is read after the MFA row lock,
/// and one reading is used for the step and every timestamp of the operation.
///
/// It is a `ForgeStore` of the MFA domain: built only from a `ForgeReady` whose verified set
/// contains both tables (`mfa::migrations()` extended). Every `*_in` call must get an
/// [`AuthTxn`] from a transaction on that same database (any connection or pool to it): the
/// writes go to the transaction's database while [`MfaStore::status`] reads the verified one, so
/// a transaction on another database, even one migrated the same way, writes where `status`
/// never looks, and nothing reports it.
#[derive(Clone)]
pub struct MfaStore {
    db: DatabaseConnection,
    keys: MfaSecretKeys,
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
        Self {
            db: proof.into_connection(),
            keys,
        }
    }
}

/// One clock reading: unix seconds and the same instant as a timestamp.
#[derive(Clone, Copy)]
struct Now {
    unix: i64,
    at: DateTime<Utc>,
}

fn read_clock(clock: &dyn Clock) -> Result<Now> {
    let unix = clock.now_unix_seconds().map_err(|_| MfaStoreError::Clock)?;
    if !(0..=STORED_MAX_MICROS / 1_000_000).contains(&unix) {
        return Err(MfaStoreError::Clock);
    }
    let at = DateTime::from_timestamp(unix, 0).ok_or(MfaStoreError::Clock)?;
    Ok(Now { unix, at })
}

/// `at` if every backend stores it, else [`MfaStoreError::Clock`]: a timestamp derived from the
/// clock (an enrolment's expiry) past 9999-12-31.
fn storable(at: DateTime<Utc>) -> Result<DateTime<Utc>> {
    if at.timestamp_micros() <= STORED_MAX_MICROS {
        Ok(at)
    } else {
        Err(MfaStoreError::Clock)
    }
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

/// Locks the account's factor row (the `Mfa` stage's lock), if there is one.
async fn lock_factor(
    db: &impl ConnectionTrait,
    account: AccountId,
) -> Result<Option<totp_factor::Model>> {
    totp_factor::Entity::find_by_id(account.get())
        .one_for_update(db)
        .await
        .map_err(database)
}

impl MfaStore {
    fn seal(&self, account: AccountId, slot: Slot, secret: &TotpSecret) -> Result<String> {
        self.keys
            .sealer
            .seal(aad(account, slot).as_bytes(), secret.expose_bytes())
            .map_err(MfaStoreError::Sealing)
    }

    /// Opens a stored secret; the flag says it was sealed with the previous key.
    fn open(&self, account: AccountId, slot: Slot, envelope: &str) -> Result<(TotpSecret, bool)> {
        let opened = self
            .keys
            .sealer
            .open(aad(account, slot).as_bytes(), envelope)
            .map_err(|error| MfaStoreError::SecretUnreadable(Some(error)))?;
        let secret = TotpSecret::from_bytes(opened.plaintext())
            .ok_or(MfaStoreError::SecretUnreadable(None))?;
        Ok((secret, opened.needs_reseal()))
    }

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
    pub async fn stage_totp_in(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        clock: &dyn Clock,
        issuer: &str,
        account_label: &str,
    ) -> Result<TotpEnrollment> {
        check_label(MfaField::Issuer, issuer)?;
        check_label(MfaField::AccountLabel, account_label)?;
        let account = txn.account();
        let db = txn.transaction();
        let row = lock_factor(db, account).await?;
        let now = read_clock(clock)?;
        let secret = TotpSecret::generate();
        let envelope = self.seal(account, Slot::Pending, &secret)?;
        let expires_at = storable(now.at + TOTP_ENROLLMENT_TTL)?;
        match row {
            Some(row) => {
                let mut active: totp_factor::ActiveModel = row.into();
                active.pending_envelope = Set(Some(envelope));
                active.pending_expires_at = Set(Some(expires_at));
                active.updated_at = Set(now.at);
                active.update(db).await.map_err(database)?;
            }
            None => {
                totp_factor::ActiveModel {
                    account_id: Set(account.get()),
                    secret_envelope: Set(None),
                    enabled_at: Set(None),
                    last_used_step: Set(None),
                    pending_envelope: Set(Some(envelope)),
                    pending_expires_at: Set(Some(expires_at)),
                    updated_at: Set(now.at),
                }
                .insert(db)
                .await
                .map_err(database)?;
            }
        }
        Ok(TotpEnrollment {
            secret_base32: secret.to_base32(),
            provisioning_uri: provisioning_uri(&secret, issuer, account_label),
            expires_at,
        })
    }

    /// Confirms the staged secret with a code from the authenticator: on
    /// [`SecondFactorOutcome::Accepted`] it becomes the active secret (replacing any earlier
    /// one) and the confirming step its last accepted step. A missing or expired staged secret
    /// (expired exactly [`TOTP_ENROLLMENT_TTL`] after staging) is
    /// [`SecondFactorOutcome::Rejected`].
    ///
    /// # Errors
    ///
    /// As [`Self::verify_totp_in`].
    pub async fn confirm_totp_in(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        budget: &SecondFactorBudget,
        clock: &dyn Clock,
        code: &str,
    ) -> Result<SecondFactorOutcome> {
        let account = txn.account();
        if let Some(limited) = admit(budget, account).await? {
            return Ok(limited);
        }
        let Some(code) = parse_code(code) else {
            return Ok(SecondFactorOutcome::Rejected);
        };
        let db = txn.transaction();
        let Some(row) = lock_factor(db, account).await? else {
            return Ok(SecondFactorOutcome::Rejected);
        };
        let now = read_clock(clock)?;
        let (Some(pending), Some(expires_at)) =
            (row.pending_envelope.clone(), row.pending_expires_at)
        else {
            return Ok(SecondFactorOutcome::Rejected);
        };
        if expires_at <= now.at {
            return Ok(SecondFactorOutcome::Rejected);
        }
        let (secret, _) = self.open(account, Slot::Pending, &pending)?;
        let Some(step) = matching_step(&secret, &code[..], now.unix) else {
            return Ok(SecondFactorOutcome::Rejected);
        };
        let active = self.seal(account, Slot::Active, &secret)?;
        let updated = totp_factor::Entity::update_many()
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
            .filter(totp_factor::Column::AccountId.eq(account.get()))
            .filter(totp_factor::Column::PendingEnvelope.eq(pending))
            .exec(db)
            .await
            .map_err(database)?;
        Ok(outcome(updated.rows_affected))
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
    /// `with_auth_transaction` callback so the transaction rolls back.
    pub async fn verify_totp_in(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        budget: &SecondFactorBudget,
        clock: &dyn Clock,
        code: &str,
    ) -> Result<SecondFactorOutcome> {
        let account = txn.account();
        if let Some(limited) = admit(budget, account).await? {
            return Ok(limited);
        }
        let Some(code) = parse_code(code) else {
            return Ok(SecondFactorOutcome::Rejected);
        };
        let db = txn.transaction();
        let Some(row) = lock_factor(db, account).await? else {
            return Ok(SecondFactorOutcome::Rejected);
        };
        let Some(envelope) = row.secret_envelope.as_deref() else {
            return Ok(SecondFactorOutcome::Rejected);
        };
        let now = read_clock(clock)?;
        let (secret, needs_reseal) = self.open(account, Slot::Active, envelope)?;
        let Some(step) = matching_step(&secret, &code[..], now.unix) else {
            return Ok(SecondFactorOutcome::Rejected);
        };
        let mut update = totp_factor::Entity::update_many()
            .col_expr(totp_factor::Column::LastUsedStep, Expr::value(Some(step)))
            .col_expr(totp_factor::Column::UpdatedAt, Expr::value(now.at));
        if needs_reseal {
            // Opened with the previous key: seal it again with the current one.
            let resealed = self.seal(account, Slot::Active, &secret)?;
            update = update.col_expr(
                totp_factor::Column::SecretEnvelope,
                Expr::value(Some(resealed)),
            );
        }
        // Bound to the secret read under the lock: a code of a replaced secret never spends a step
        // of the new one, even if the row changed between the read and this update.
        let updated = update
            .filter(totp_factor::Column::AccountId.eq(account.get()))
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

    /// Replaces the account's recovery codes with `count` new ones (`1..=`[`MAX_RECOVERY_CODES`];
    /// [`super::DEFAULT_RECOVERY_CODES`] is the usual count) and returns them, to show once.
    ///
    /// The old codes are deleted before the new ones are inserted, in the auth transaction. On
    /// an error, return it from the `with_auth_transaction` callback so the transaction rolls
    /// back: committing could keep the deletion without the new codes. Cancelling the whole
    /// `with_auth_transaction` call rolls back too, but cancelling only this method's future
    /// inside the callback (a `timeout` around it, say) does not end the transaction: return that
    /// timeout from the callback as an error, never swallow it and return `Ok`. Show the codes only after `with_auth_transaction` returned `Ok` (committed),
    /// so the user never writes down codes that were not stored.
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::InvalidEntry`] for a count out of range (nothing changed),
    /// [`MfaStoreError::Clock`] and [`MfaStoreError::Database`].
    pub async fn replace_recovery_codes_in(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        clock: &dyn Clock,
        count: usize,
    ) -> Result<RecoveryCodes> {
        if !(1..=MAX_RECOVERY_CODES).contains(&count) {
            return Err(MfaStoreError::InvalidEntry {
                field: MfaField::RecoveryCodeCount,
                problem: MfaFieldProblem::OutOfRange {
                    min: 1,
                    max: MAX_RECOVERY_CODES,
                },
            });
        }
        let account = txn.account();
        let db = txn.transaction();
        lock_factor(db, account).await?;
        let now = read_clock(clock)?;
        let (codes, hashes) = RecoveryCodes::generate(count);
        recovery_code::Entity::delete_many()
            .filter(recovery_code::Column::AccountId.eq(account.get()))
            .exec(db)
            .await
            .map_err(database)?;
        recovery_code::Entity::insert_many(hashes.into_iter().map(|hash| {
            recovery_code::ActiveModel {
                account_id: Set(account.get()),
                code_hash: Set(hash.into_string()),
                used_at: Set(None),
                created_at: Set(now.at),
                ..Default::default()
            }
        }))
        .exec(db)
        .await
        .map_err(database)?;
        Ok(codes)
    }

    /// Consumes one of the account's recovery codes. One attempt of `budget` is taken first.
    /// Whitespace and `-` in the input are ignored and letters are uppercased; anything else
    /// than [`super::RECOVERY_CODE_CHARS`] base32 characters is rejected without a query. A
    /// code is accepted at most once, even concurrently, and never for another account.
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Budget`], [`MfaStoreError::Clock`] and [`MfaStoreError::Database`].
    pub async fn use_recovery_code_in(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        budget: &SecondFactorBudget,
        clock: &dyn Clock,
        input: &str,
    ) -> Result<SecondFactorOutcome> {
        let account = txn.account();
        if let Some(limited) = admit(budget, account).await? {
            return Ok(limited);
        }
        let Some(hash) = RecoveryCodeHash::from_input(input) else {
            return Ok(SecondFactorOutcome::Rejected);
        };
        let db = txn.transaction();
        lock_factor(db, account).await?;
        let now = read_clock(clock)?;
        let updated = recovery_code::Entity::update_many()
            .col_expr(recovery_code::Column::UsedAt, Expr::value(Some(now.at)))
            .filter(recovery_code::Column::AccountId.eq(account.get()))
            .filter(recovery_code::Column::CodeHash.eq(hash.as_str()))
            .filter(recovery_code::Column::UsedAt.is_null())
            .exec(db)
            .await
            .map_err(database)?;
        Ok(outcome(updated.rows_affected))
    }

    /// Adopts an active TOTP secret from the product's own MFA table, for its one-off import
    /// migration: `secret` is the raw secret the product decrypted with its own key and
    /// context, `enabled_at` when the product enabled it. The secret is sealed with Forge's keys
    /// and context and replaces any active secret and staged enrolment of the account.
    ///
    /// `last_used_step` carries the product's replay state over: the latest step it accepted a
    /// code for (its own used-step records, at their maximum). The guarantee is about steps:
    /// steps up to and including the mark are rejected after the import. That covers every code
    /// the product accepted only if the product recorded the step Forge would spend, the later
    /// one when two steps of the window share six digits; a product that recorded the earlier
    /// one can see those digits accepted once more for the later step. A product that cannot
    /// rule this out stops its TOTP verification until its last window has passed before the
    /// import, as for `None`.
    ///
    /// `None` starts the replay marker empty, which is safe only when no step the product
    /// accepted can still be in Forge's window: **stop the product's TOTP verification before
    /// importing with `None`, for as long as its last accepted step can stay inside Forge's
    /// window**. That is 90 seconds (three steps) when the product accepts at most one step
    /// ahead, as Forge does, and its clock agrees with Forge's; add one step for each further step
    /// it accepts ahead and the clock difference between the two.
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::InvalidEntry`] for a secret outside
    /// [`super::MIN_TOTP_SECRET_BYTES`]`..=`[`super::MAX_TOTP_SECRET_BYTES`], an `enabled_at`
    /// outside 1000-01-01T00:00:00 to 9999-12-31T23:59:59.499999 (UTC) or a `last_used_step` after
    /// the current window
    /// ([`MfaFieldProblem::AfterTheWindow`]: it would block every code until then) (nothing
    /// changed), [`MfaStoreError::Clock`], [`MfaStoreError::Sealing`] and
    /// [`MfaStoreError::Database`].
    pub async fn adopt_totp_secret_in(
        &self,
        txn: &AuthTxn<'_, Mfa>,
        clock: &dyn Clock,
        secret: &[u8],
        enabled_at: DateTime<Utc>,
        last_used_step: Option<TotpStep>,
    ) -> Result<()> {
        let secret = TotpSecret::from_bytes(secret).ok_or(MfaStoreError::InvalidEntry {
            field: MfaField::AdoptedSecret,
            problem: MfaFieldProblem::OutOfRange {
                min: super::totp::MIN_TOTP_SECRET_BYTES,
                max: super::totp::MAX_TOTP_SECRET_BYTES,
            },
        })?;
        if !(STORED_MIN_MICROS..=STORED_MAX_MICROS).contains(&enabled_at.timestamp_micros()) {
            return Err(MfaStoreError::InvalidEntry {
                field: MfaField::AdoptedEnabledAt,
                problem: MfaFieldProblem::OutsideStoredRange,
            });
        }
        let account = txn.account();
        let db = txn.transaction();
        let row = lock_factor(db, account).await?;
        let now = read_clock(clock)?;
        if last_used_step.is_some_and(|step| {
            step.get() > (now.unix / super::totp::TOTP_STEP_SECONDS) + super::totp::TOTP_SKEW_STEPS
        }) {
            return Err(MfaStoreError::InvalidEntry {
                field: MfaField::AdoptedLastUsedStep,
                problem: MfaFieldProblem::AfterTheWindow,
            });
        }
        let envelope = self.seal(account, Slot::Active, &secret)?;
        let model = totp_factor::ActiveModel {
            account_id: Set(account.get()),
            secret_envelope: Set(Some(envelope)),
            enabled_at: Set(Some(enabled_at)),
            last_used_step: Set(last_used_step.map(TotpStep::get)),
            pending_envelope: Set(None),
            pending_expires_at: Set(None),
            updated_at: Set(now.at),
        };
        if row.is_some() {
            model.update(db).await.map_err(database)?;
        } else {
            model.insert(db).await.map_err(database)?;
        }
        Ok(())
    }

    /// Removes every second factor of the account: its TOTP secret, any staged enrolment and
    /// every recovery code. For account deletion and for an administrator's reset; the product
    /// decides who may do either.
    ///
    /// Two statements run in the auth transaction (the TOTP row, then the recovery codes). On an
    /// error, return it from the `with_auth_transaction` callback so the transaction rolls back:
    /// committing after the first statement could remove the TOTP secret and keep the recovery
    /// codes. Cancelling the whole `with_auth_transaction` call rolls back too, but cancelling only
    /// this method's future inside the callback (a `timeout` around it, say) does not end the
    /// transaction: return that timeout from the callback as an error, never swallow it and return
    /// `Ok`. Report the reset only after
    /// `with_auth_transaction` returned `Ok` (committed).
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Database`].
    pub async fn delete_account_in(&self, txn: &AuthTxn<'_, Mfa>) -> Result<MfaRemoval> {
        let account = txn.account();
        let db = txn.transaction();
        let factor = totp_factor::Entity::delete_many()
            .filter(totp_factor::Column::AccountId.eq(account.get()))
            .exec(db)
            .await
            .map_err(database)?;
        let codes = recovery_code::Entity::delete_many()
            .filter(recovery_code::Column::AccountId.eq(account.get()))
            .exec(db)
            .await
            .map_err(database)?;
        Ok(MfaRemoval {
            totp_factor: factor.rows_affected > 0,
            recovery_codes: codes.rows_affected,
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
            recovery_codes_remaining: u64::try_from(remaining)
                .map_err(|_| database(DbErr::Custom("a negative recovery code count".into())))?,
        })
    }
}

/// Takes one budget attempt: `Some` with the outcome to return when it was not admitted.
async fn admit(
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

/// Exactly one row changed: the conditional update won.
const fn outcome(rows_affected: u64) -> SecondFactorOutcome {
    if rows_affected == 1 {
        SecondFactorOutcome::Accepted
    } else {
        SecondFactorOutcome::Rejected
    }
}
