//! Cooldowns between verification sends: the `aster_forge_auth_verification_cooldowns` table and
//! its store.

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_db::DbError;
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock::{self, Locked};
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::time::storable;
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _, Set,
};

use super::cleanup::delete_fenced;
use super::{DOMAIN, VerificationFieldProblem, VerificationPurpose, VerificationSubject};
use crate::AuthTxn;
use crate::account::stage::{Cooldown, Holder};

pub(crate) mod entity;
mod error;
mod key;
#[cfg(feature = "test-support")]
mod test_support;

pub use crate::setting::{CooldownPeriod, CooldownPeriodBounds};
pub use error::{CooldownField, CooldownStoreError};
pub use key::{COOLDOWN_KEY_LABEL, CooldownKey};

use entity as cooldown;
use error::{Result, invalid};

const ADDRESS_PREFIX: &str = "address:";

/// Whom a cooldown is for. One cooldown per purpose and subject; the table stores only the
/// subject's keyed digest ([`CooldownKey`]).
///
/// | Subject | Encoded (then digested) |
/// |---|---|
/// | [`Self::Subject`] of [`VerificationSubject::account_of`] for account 42 | `account:42` |
/// | [`Self::Subject`] of [`VerificationSubject::flow`] | `flow:<64 lowercase hex>` |
/// | [`Self::Subject`] of [`VerificationSubject::product_flow`] | `<rdns>#<id>` |
/// | [`Self::Address`] of `Alice@Example.COM` (parsed) | `address:alice@example.com` |
///
/// Account, flow and product-flow subjects are the token subjects, built the same way: an
/// account subject only from a transaction holding the account, and
/// [`CooldownStore::try_start_in`] refuses it in a transaction holding another account or none
/// ([`CooldownStoreError::AccountNotHeld`]). An address is any [`NormalizedEmail`], registered
/// or not, so an anonymous request (a password reset for an address) cools down without
/// revealing whether an account has it. The encodings cannot collide: a reverse-DNS name
/// contains no `:`.
#[derive(Clone, Copy, Debug)]
pub enum CooldownSubject<'a> {
    /// A token subject: an account, a Forge flow or a product flow.
    Subject(&'a VerificationSubject),
    /// An email address in its canonical form.
    Address(&'a NormalizedEmail),
}

impl CooldownSubject<'_> {
    /// The encoded subject, before it is digested.
    fn encode(self) -> String {
        match self {
            Self::Subject(subject) => subject.as_str().to_owned(),
            Self::Address(address) => format!("{ADDRESS_PREFIX}{}", address.as_str()),
        }
    }
}

/// The answer to [`CooldownStore::try_start_in`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum CooldownDecision {
    /// No subject was cooling down: the cooldown of every subject now runs for the period,
    /// from the store's clock reading. Send what it guards.
    Started,
    /// A subject is still cooling down: nothing was started and no cooldown was extended. Send
    /// nothing. `retry_after` is the longest wait among the subjects, rounded up to whole
    /// seconds, from 1 to the period (a clock that stepped back waits no longer than the
    /// period). Whether the requester learns it is the product's choice: an anonymous
    /// request answers the same as when it sent.
    CoolingDown {
        /// How long until a start can succeed.
        retry_after: Duration,
    },
}

impl CooldownDecision {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::CoolingDown { .. } => "cooling_down",
        }
    }
}

/// The `aster_forge_auth_verification_cooldowns` table (features `verification` and `store`):
/// how often something is sent per purpose and subject (an address, an account or a flow).
///
/// - **Start or refuse.** [`Self::try_start_in`] starts the cooldowns of its subjects when none
///   is running, or else refuses and changes nothing: a refusal never extends a cooldown.
/// - **With the send's transaction.** A start is a write of the caller's transaction, so a
///   rolled-back send (an issue that failed, say) leaves no cooldown, and two instances agree
///   exactly: there is no cache and no fallback.
/// - **No subject in clear.** Rows hold the purpose and the subject's HMAC-SHA-256 under the
///   [`CooldownKey`]; an address nobody registered is never stored, in clear or as a hash a
///   dictionary reverses.
///
/// Every start takes an [`AuthTxn`] at the `Cooldown` stage of the lock order (account → flow →
/// mfa → **cooldown** → token → identity) inside the product's
/// transaction of an [`AuthConnection`](crate::AuthConnection); anonymous requests use it
/// without an account. It locks its rows first, in digest order, and reads the clock after the
/// locks (an [`aster_forge_db::clock::Clock`], which reads only with a lock witness, #286),
/// so a start that waited decides at the time it ran. Times have microsecond precision (the
/// shared [`aster_forge_utils::time`] check).
///
/// It is a `ForgeStore` of the auth domain: built only from a `ForgeReady` whose verified set
/// contains its table (`verification::migrations()` extended). The table holds at most one row
/// per purpose and subject; [`Self::delete_expired`] removes rows whose cooldown ended. Every
/// [`Self::try_start_in`] must get an [`AuthTxn`] from a transaction on that same database (any
/// connection or pool to it): a start in a transaction on another database, even one migrated the
/// same way, cools down where [`Self::delete_expired`] never looks, and nothing reports it.
///
/// A start returns its error for the callback to return, so the transaction rolls back.
/// Cancelling the whole transaction call rolls back too, but cancelling only the
/// start's future inside the callback (a `timeout` around it, say) does not end the transaction:
/// a start cancelled after its locks may leave dead placeholder rows, or a started cooldown the
/// caller never saw. Return such a timeout from the callback as an error, never swallow it and
/// return `Ok`.
#[derive(Clone)]
pub struct CooldownStore {
    db: DatabaseConnection,
    clock: Clock,
    key: CooldownKey,
}

impl std::fmt::Debug for CooldownStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CooldownStore")
            .finish_non_exhaustive()
    }
}

impl ForgeStore for CooldownStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = CooldownKey;

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<cooldown::Entity>()]
    }

    fn assemble(proof: Verified<Self>, key: CooldownKey) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock, key }
    }
}

/// A positive wait in whole seconds, rounded up so a wait of a fraction of a second still asks
/// for one; `None` past `u64` seconds.
fn wait_secs(wait: TimeDelta) -> Option<u64> {
    let whole = u64::try_from(wait.num_seconds()).ok()?;
    let fraction = wait - TimeDelta::seconds(wait.num_seconds());
    if fraction > TimeDelta::zero() {
        whole.checked_add(1)
    } else {
        Some(whole)
    }
}

fn database(error: sea_orm::DbErr) -> CooldownStoreError {
    CooldownStoreError::Database(DbError::from(error))
}

/// The rows of `purpose` and `digests`.
fn rows(purpose: &VerificationPurpose, digests: &[String]) -> Condition {
    Condition::all()
        .add(cooldown::Column::Purpose.eq(purpose.as_str()))
        .add(cooldown::Column::SubjectDigest.is_in(digests.iter().map(String::as_str)))
}

/// Ensure-and-lock for one row: inserts a placeholder whose cooldown ended at the epoch when
/// there is none, or else changes nothing, either way holding the row's exclusive lock
/// (`PostgreSQL`, `MySQL`; on `SQLite` the transaction holds the writer lock from
/// `BEGIN IMMEDIATE`, #255), and returns the row as read under it: a locking read, so `MySQL`'s
/// snapshot cannot hide a start committed while this waited. No shared lock is ever upgraded.
async fn ensure_locked<'t>(
    db: &'t impl InTransaction,
    purpose: &VerificationPurpose,
    digest: &str,
) -> Result<Locked<'t, cooldown::Model>> {
    let placeholder = cooldown::ActiveModel {
        purpose: Set(purpose.as_str().to_owned()),
        subject_digest: Set(digest.to_owned()),
        available_at: Set(DateTime::UNIX_EPOCH),
    };
    let ensured = lock::ensure_locked(
        db,
        placeholder,
        [cooldown::Column::Purpose, cooldown::Column::SubjectDigest],
    )
    .await
    .map_err(database)?;
    aster_forge_db::pause_point!("verification_cooldowns.locked");
    Ok(ensured)
}

impl CooldownStore {
    /// Deletes every cooldown of the account the transaction holds, of every purpose, for the
    /// product's account deletion, in its transaction: a later account with the same id must not
    /// inherit them. Returns how many it deleted. The cooldown of the account's address stays: it
    /// belongs to the address ([`CooldownSubject::Address`]).
    ///
    /// # Errors
    ///
    /// [`CooldownStoreError::Database`]; return it from the callback.
    pub async fn delete_account_in(&self, txn: &AuthTxn<'_, Cooldown>) -> Result<u64> {
        let digest = self
            .key
            .digest(&VerificationSubject::encoded_account(txn.account()));
        let removed = cooldown::Entity::delete_many()
            .filter(cooldown::Column::SubjectDigest.eq(digest))
            .exec(&txn.transaction())
            .await
            .map_err(database)?;
        Ok(removed.rows_affected)
    }

    /// Starts the cooldown of `purpose` for every subject in `subjects`, all or nothing: when
    /// none is cooling down, each now runs until `now + period` and the answer is
    /// [`CooldownDecision::Started`]; when any is, nothing changes and the answer is
    /// [`CooldownDecision::CoolingDown`] with the longest wait. A subject is cooling down while
    /// `now < available_at`: started at `t0`, it refuses through `t0 + period - 1` and starts
    /// again at `t0 + period`.
    ///
    /// It locks this call's rows in digest order, so concurrent calls over overlapping subject
    /// sets, listed in any order, queue instead of deadlocking; then it reads the clock. A subject
    /// listed twice counts once. Call it before issuing what it guards, in the same transaction:
    /// returning an error from the callback afterwards rolls the start back.
    ///
    /// **The order covers one call.** Rows stay locked until the transaction ends, so a second
    /// call in the same transaction locks its rows after the first call's. Pass every subject of
    /// one decision in one call. When a flow needs separate decisions (an email change refuses
    /// while the account cools down but only skips the mail while the new address does), make the
    /// calls in the same order in every transaction, the account's then the address's. Two
    /// transactions that start overlapping rows in opposite orders across calls can deadlock:
    /// `PostgreSQL` and `MySQL` then abort one, whose call fails with
    /// [`CooldownStoreError::Database`], a retryable deadlock (`DbError::is_retryable`); retry the
    /// whole transaction call. `SQLite` serializes write transactions and does not
    /// deadlock here.
    ///
    /// # Errors
    ///
    /// [`CooldownStoreError::InvalidEntry`] for no subjects (field
    /// [`CooldownField::Subjects`]); [`CooldownStoreError::AccountNotHeld`] for an account
    /// subject the transaction does not hold, before anything is written;
    /// [`CooldownStoreError::Clock`] and [`CooldownStoreError::Database`]. Return the error from
    /// the callback so the transaction rolls back; a timeout around this call too (see the
    /// type's docs).
    pub async fn try_start_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Cooldown, H>,
        purpose: &VerificationPurpose,
        subjects: &[CooldownSubject<'_>],
        period: CooldownPeriod,
    ) -> Result<CooldownDecision> {
        if subjects.is_empty() {
            return Err(invalid(
                CooldownField::Subjects,
                VerificationFieldProblem::Empty,
            ));
        }
        let held = txn.held_account();
        for subject in subjects {
            if let CooldownSubject::Subject(subject) = subject
                && let Some(account) = subject.account()
                && held != Some(account)
            {
                return Err(CooldownStoreError::AccountNotHeld);
            }
        }
        let mut digests: Vec<String> = subjects
            .iter()
            .map(|subject| self.key.digest(&subject.encode()))
            .collect();
        digests.sort_unstable();
        digests.dedup();

        let db = &txn.transaction();
        // `subjects` is not empty, so neither are the digests: the last ensure is the witness the
        // clock reads after, once every row is locked.
        let Some((last, earlier)) = digests.split_last() else {
            return Err(invalid(
                CooldownField::Subjects,
                VerificationFieldProblem::Empty,
            ));
        };
        // Each row is read under its own lock, which it keeps until the transaction ends.
        let mut current = Vec::with_capacity(digests.len());
        for digest in earlier {
            current.push(ensure_locked(db, purpose, digest).await?.into_row());
        }
        let all_locked = ensure_locked(db, purpose, last).await?;
        let now = self
            .clock
            .now(&all_locked)
            .map_err(|_| CooldownStoreError::Clock)?;
        current.push(all_locked.into_row());

        // Stored ends minus a reading: negative once a cooldown ended, and longer than the
        // period after the clock stepped back, so the wait is clamped to `1..=period`.
        let wait = current
            .iter()
            .map(|row| row.available_at - now)
            .max()
            .unwrap_or(TimeDelta::zero());
        if wait > TimeDelta::zero() {
            let most = u64::from(period.as_secs());
            let secs = wait_secs(wait).map_or(most, |secs| secs.min(most));
            let decision = CooldownDecision::CoolingDown {
                retry_after: Duration::from_secs(secs),
            };
            aster_forge_logging::debug!(
                purpose = purpose.as_str(),
                decision = decision.as_str(),
                retry_after_ms = secs.saturating_mul(1000),
                "verification cooldown decided"
            );
            return Ok(decision);
        }
        let available_at = storable(now + TimeDelta::seconds(i64::from(period.as_secs())))
            .map_err(|_| CooldownStoreError::Clock)?;
        cooldown::Entity::update_many()
            .col_expr(cooldown::Column::AvailableAt, Expr::value(available_at))
            .filter(rows(purpose, &digests))
            .exec(db)
            .await
            .map_err(database)?;
        aster_forge_logging::debug!(
            purpose = purpose.as_str(),
            decision = CooldownDecision::Started.as_str(),
            "verification cooldown decided"
        );
        Ok(CooldownDecision::Started)
    }

    /// Deletes up to `limit` rows whose cooldown ended by now, oldest first, in batches of at
    /// most 256 rows each committed on its own, and returns how many it deleted. A cooldown
    /// started between the select and the delete is not deleted: the delete matches each row's
    /// selected `available_at`, so a restart counts even when the restarting instance's clock
    /// lags this one's by more than the period. The table holds at most one row per purpose and
    /// subject, and ended rows stay until this removes them; run it periodically.
    ///
    /// # Errors
    ///
    /// [`CooldownStoreError::Clock`] and [`CooldownStoreError::Database`]; batches deleted
    /// before an error stay deleted.
    pub async fn delete_expired(&self, limit: NonZeroU32) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::RowLocksOf(
                "a cooldown start that locked a cooldown before it ended",
            ))
            .map_err(|_| CooldownStoreError::Clock)?;
        let deleted = delete_fenced::<cooldown::Entity, (String, String, DateTime<Utc>)>(
            &self.db,
            limit,
            || {
                cooldown::Entity::find()
                    .select_only()
                    .column(cooldown::Column::Purpose)
                    .column(cooldown::Column::SubjectDigest)
                    .column(cooldown::Column::AvailableAt)
                    .filter(cooldown::Column::AvailableAt.lte(now))
                    .order_by_asc(cooldown::Column::AvailableAt)
            },
            // A start moves the end to its own `now + period`, never back to the selected value:
            // the selected end is gone after a restart, whatever the restarting clock read.
            |(purpose, digest, available_at)| {
                Condition::all()
                    .add(cooldown::Column::Purpose.eq(purpose.as_str()))
                    .add(cooldown::Column::SubjectDigest.eq(digest.as_str()))
                    .add(cooldown::Column::AvailableAt.eq(*available_at))
            },
        )
        .await
        .map_err(database)?;
        aster_forge_logging::debug!(
            table = "aster_forge_auth_verification_cooldowns",
            deleted,
            limit = limit.get(),
            "expired verification rows deleted"
        );
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests;
