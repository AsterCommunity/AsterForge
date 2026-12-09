//! Mail allowances between verification sends: the `aster_forge_auth_verification_cooldowns`
//! table of allowance slots and its store. Allowances in `allowance`, taking and clearing slots
//! in `take`, the store and its upkeep here.

use std::num::NonZeroU32;

use aster_forge_db::DbError;
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock::{self, Locked};
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _, Set,
};

use super::cleanup::delete_fenced;
use super::{DOMAIN, VerificationFieldProblem, VerificationPurpose, VerificationSubject};
use crate::AuthTxn;
use crate::account::stage::{Cooldown, Holder};

mod allowance;
pub(crate) mod entity;
mod error;
mod key;
mod take;
#[cfg(feature = "test-support")]
mod test_support;

pub use crate::setting::{
    AllowanceCount, AllowanceCountBounds, CooldownPeriod, CooldownPeriodBounds,
};
pub use allowance::{Allowance, AllowanceDecision, AllowanceWindow, MAX_ALLOWANCE_WINDOWS};
pub use error::{CooldownField, CooldownStoreError};
pub use key::{COOLDOWN_KEY_LABEL, CooldownKey};
#[cfg(feature = "test-support")]
pub use test_support::AllowanceSlotSnapshot;

use entity as cooldown;
use error::{Result, invalid};

const ADDRESS_PREFIX: &str = "address:";

/// Whom an allowance is for. Each purpose and subject has its own slots; the table stores only
/// the subject's keyed digest ([`CooldownKey`]).
///
/// | Subject | Encoded (then digested) |
/// |---|---|
/// | [`Self::Subject`] of [`VerificationSubject::account_of`] for account 42 | `account:42` |
/// | [`Self::Subject`] of [`VerificationSubject::flow`] | `flow:<64 lowercase hex>` |
/// | [`Self::Subject`] of [`VerificationSubject::product_flow`] | `<rdns>#<id>` |
/// | [`Self::Address`] of `Alice@Example.COM` (parsed) | `address:alice@example.com` |
/// | [`Self::Pair`] of account 42 and that address | `account:42\|address:alice@example.com` |
///
/// Account, flow and product-flow subjects are the token subjects, built the same way: an
/// account subject only from a transaction holding the account, and the store refuses it, alone
/// or in a pair, in a transaction holding another account or none
/// ([`CooldownStoreError::AccountNotHeld`]). An address is any [`NormalizedEmail`], registered
/// or not, so an anonymous request (a password reset for an address) is limited without
/// revealing whether an account has it. A pair limits one requester's mail to one address ("3
/// a day to the same address"). The encodings cannot collide: only an address starts with
/// `address:` (a token subject starts with `account:`, `flow:` or a reverse-DNS name, which
/// contains no `:`), and of the rest only a pair contains `|`.
#[derive(Clone, Copy, Debug)]
pub enum CooldownSubject<'a> {
    /// A token subject: an account, a Forge flow or a product flow.
    Subject(&'a VerificationSubject),
    /// An email address in its canonical form.
    Address(&'a NormalizedEmail),
    /// A requester (a token subject) and an address it sends to.
    Pair(&'a VerificationSubject, &'a NormalizedEmail),
}

impl CooldownSubject<'_> {
    /// The encoded subject, before it is digested (see the type's table).
    fn encode(self) -> String {
        match self {
            Self::Subject(subject) => subject.as_str().to_owned(),
            Self::Address(address) => format!("{ADDRESS_PREFIX}{}", address.as_str()),
            Self::Pair(subject, address) => {
                format!("{}|{ADDRESS_PREFIX}{}", subject.as_str(), address.as_str())
            }
        }
    }

    /// The account this subject names, alone or in a pair.
    fn account(self) -> Option<crate::AccountId> {
        match self {
            Self::Subject(subject) | Self::Pair(subject, _) => subject.account(),
            Self::Address(_) => None,
        }
    }
}

/// The `aster_forge_auth_verification_cooldowns` table (features `verification` and `store`):
/// how often something is sent per purpose and subject (an address, an account, a flow, or a
/// requester and an address), as an [`Allowance`] of windows whose takes are stored slots.
///
/// - **Take or refuse.** [`Self::try_take_in`] takes a slot in every window of every subject
///   when each has a free one, or else refuses and moves no slot: a refusal never extends a
///   wait. [`Self::clear_in`] frees a purpose's slots ("using a link clears that purpose's
///   allowance").
/// - **With the send's transaction.** A take is a write of the caller's transaction, so a
///   rolled-back send (an issue that failed, say) takes nothing, and two instances agree
///   exactly: there is no cache and no fallback.
/// - **No subject in clear.** Rows hold the purpose and the subject's HMAC-SHA-256 under the
///   [`CooldownKey`]; an address nobody registered is never stored, in clear or as a hash a
///   dictionary reverses.
///
/// Every write takes an [`AuthTxn`] at the `Cooldown` stage of the lock order (account → flow →
/// mfa → **cooldown** → token → identity) inside the product's
/// transaction of an [`AuthConnection`](crate::AuthConnection); anonymous requests use it
/// without an account. A take locks its rows first, in key order (digest, period, slot), and
/// reads the clock after the last lock (an [`aster_forge_db::clock::Clock`], which reads only
/// with a lock witness, #286), so a take that waited decides at the time it ran. Times have
/// microsecond precision (the shared [`aster_forge_utils::time`] check).
///
/// It is a `ForgeStore` of the auth domain: built only from a `ForgeReady` whose verified set
/// contains its table (`verification::migrations()` extended). The table holds one row per slot
/// a take locked: subjects × the windows' counts, for each purpose. [`Self::delete_expired`]
/// removes rows whose slot is free again, so it holds only the slots still taken; run it
/// periodically. Every write must get an [`AuthTxn`] from a transaction on that same database
/// (any connection or pool to it): a take in a transaction on another database, even one
/// migrated the same way, counts where [`Self::delete_expired`] never looks, and nothing reports
/// it.
///
/// A write returns its error for the callback to return, so the transaction rolls back.
/// Cancelling the whole transaction call rolls back too, but cancelling only the
/// take's future inside the callback (a `timeout` around it, say) does not end the transaction:
/// a take cancelled after its locks may leave free placeholder rows, or a taken slot the caller
/// never saw. Return such a timeout from the callback as an error, never swallow it and return
/// `Ok`.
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

/// One selected slot row of [`CooldownStore::delete_expired`], with the time that fences it.
type FencedSlot = (String, String, i32, i16, DateTime<Utc>);

fn database(error: sea_orm::DbErr) -> CooldownStoreError {
    CooldownStoreError::Database(DbError::from(error))
}

/// One slot's key: a subject's digest, a window's period and the slot's number.
#[derive(Clone, Copy, Debug)]
struct SlotKey<'a> {
    digest: &'a str,
    period_secs: i32,
    slot: i16,
}

/// The row of `purpose` and `key`.
fn slot_row(purpose: &VerificationPurpose, key: SlotKey<'_>) -> Condition {
    Condition::all()
        .add(cooldown::Column::SubjectDigest.eq(key.digest))
        .add(cooldown::Column::Purpose.eq(purpose.as_str()))
        .add(cooldown::Column::PeriodSecs.eq(key.period_secs))
        .add(cooldown::Column::Slot.eq(key.slot))
}

/// Ensure-and-lock for one slot: inserts a free placeholder (free since the epoch) when there is
/// none, or else changes nothing, either way holding the row's exclusive lock (`PostgreSQL`,
/// `MySQL`; on `SQLite` the transaction holds the writer lock from `BEGIN IMMEDIATE`, #255), and
/// returns the row as read under it: a locking read, so `MySQL`'s snapshot cannot hide a take
/// committed while this waited. No shared lock is ever upgraded.
async fn ensure_locked<'t>(
    db: &'t impl InTransaction,
    purpose: &VerificationPurpose,
    key: SlotKey<'_>,
) -> Result<Locked<'t, cooldown::Model>> {
    let placeholder = cooldown::ActiveModel {
        subject_digest: Set(key.digest.to_owned()),
        purpose: Set(purpose.as_str().to_owned()),
        period_secs: Set(key.period_secs),
        slot: Set(key.slot),
        available_at: Set(DateTime::UNIX_EPOCH),
    };
    let ensured = lock::ensure_locked(
        db,
        placeholder,
        [
            cooldown::Column::SubjectDigest,
            cooldown::Column::Purpose,
            cooldown::Column::PeriodSecs,
            cooldown::Column::Slot,
        ],
    )
    .await
    .map_err(database)?;
    aster_forge_db::pause_point!("verification_cooldowns.locked");
    Ok(ensured)
}

/// The digests of `subjects`, sorted and without repeats (the lock order), after checking that
/// there is one and that every account they name is the one `held`.
fn digests_of(
    key: &CooldownKey,
    subjects: &[CooldownSubject<'_>],
    held: Option<crate::AccountId>,
) -> Result<Vec<String>> {
    if subjects.is_empty() {
        return Err(invalid(
            CooldownField::Subjects,
            VerificationFieldProblem::Empty,
        ));
    }
    if subjects.iter().any(|subject| {
        subject
            .account()
            .is_some_and(|account| held != Some(account))
    }) {
        return Err(CooldownStoreError::AccountNotHeld);
    }
    let mut digests: Vec<String> = subjects
        .iter()
        .map(|subject| key.digest(&subject.encode()))
        .collect();
    digests.sort_unstable();
    digests.dedup();
    Ok(digests)
}

impl CooldownStore {
    /// Deletes every slot of the account the transaction holds, of every purpose, for the
    /// product's account deletion, in its transaction: a later account with the same id must not
    /// inherit them. Returns how many it deleted. The slots of the account's address stay: they
    /// belong to the address ([`CooldownSubject::Address`]). So do the account's pairs
    /// ([`CooldownSubject::Pair`]), whose digest does not name the account alone: they end with
    /// their periods (at most a day) and [`Self::delete_expired`] removes them, and account ids
    /// are never reused.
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

    /// Deletes up to `limit` slot rows that are free again by now (taken slots whose period
    /// passed, and the free placeholders takes leave), oldest first, in batches of at most 256
    /// rows each committed on its own, and returns how many it deleted. A slot taken between the
    /// select and the delete is not deleted: the delete matches each row's selected
    /// `available_at`, so a take counts even when the taking instance's clock lags this one's by
    /// more than the period. Rows stay until this removes them; run it periodically.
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
        let deleted = delete_fenced::<cooldown::Entity, FencedSlot>(
            &self.db,
            limit,
            || {
                cooldown::Entity::find()
                    .select_only()
                    .column(cooldown::Column::SubjectDigest)
                    .column(cooldown::Column::Purpose)
                    .column(cooldown::Column::PeriodSecs)
                    .column(cooldown::Column::Slot)
                    .column(cooldown::Column::AvailableAt)
                    .filter(cooldown::Column::AvailableAt.lte(now))
                    .order_by_asc(cooldown::Column::AvailableAt)
            },
            // A take moves the slot to its own `now + period`, never back to the selected value:
            // the selected time is gone after a take, whatever the taking clock read.
            |(digest, purpose, period_secs, slot, available_at)| {
                Condition::all()
                    .add(cooldown::Column::SubjectDigest.eq(digest.as_str()))
                    .add(cooldown::Column::Purpose.eq(purpose.as_str()))
                    .add(cooldown::Column::PeriodSecs.eq(*period_secs))
                    .add(cooldown::Column::Slot.eq(*slot))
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
