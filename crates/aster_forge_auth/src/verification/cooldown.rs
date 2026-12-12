//! Mail allowances between verification sends: the `aster_forge_auth_verification_cooldowns`
//! table of allowance slots and its store. Allowances in `allowance`, taking and clearing slots
//! in `take`, the store and its upkeep here.

use aster_forge_db::DbError;
use aster_forge_db::clock::Clock;
use aster_forge_db::lock::{self, Locked, LockingSelect as _};
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, TimeDelta};
use sea_orm::{
    ColumnTrait as _, Condition, DatabaseConnection, EntityTrait as _, QueryFilter as _,
};

use super::{
    VERIFICATION_DOMAIN, VerificationFieldProblem, VerificationPurpose, VerificationSubject,
};
use crate::AuthTxn;
use crate::stage::Cooldown;

mod allowance;
pub(crate) mod entity;
mod error;
mod key;
mod take;
#[cfg(feature = "test-support")]
mod test_support;
#[cfg(any(feature = "flows", feature = "test-support"))]
mod upkeep;

pub use crate::shared::setting::{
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

/// The `aster_forge_auth_verification_cooldowns` table (feature `verification`):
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
    #[cfg_attr(
        not(any(feature = "flows", feature = "test-support")),
        expect(
            dead_code,
            reason = "only the account flows' upkeep and the test support read the store's own connection"
        )
    )]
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
    const DOMAIN: ReverseDns = VERIFICATION_DOMAIN;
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
    let placeholder = cooldown::Model {
        subject_digest: key.digest.to_owned(),
        purpose: purpose.as_str().to_owned(),
        period_secs: key.period_secs,
        slot: key.slot,
        available_at: DateTime::UNIX_EPOCH,
    };
    let ensured = lock::ensure_locked(db, placeholder)
        .await
        .map_err(CooldownStoreError::Database)?;
    aster_forge_db::pause_point!("verification_cooldowns.locked");
    Ok(ensured)
}

/// A slot row's whole primary key: digest, purpose, period, slot. Tuples order as the key does.
type RowKey = (String, String, i32, i16);

/// The row of `key`.
fn row_of(key: &RowKey) -> Condition {
    Condition::all()
        .add(cooldown::Column::SubjectDigest.eq(key.0.as_str()))
        .add(cooldown::Column::Purpose.eq(key.1.as_str()))
        .add(cooldown::Column::PeriodSecs.eq(key.2))
        .add(cooldown::Column::Slot.eq(key.3))
}

/// How [`lock_rows`] treats a row another transaction holds.
#[derive(Clone, Copy, Debug)]
enum WhenHeld {
    /// Wait for it.
    Wait,
    /// Leave it (`SKIP LOCKED`).
    #[cfg_attr(
        not(any(feature = "flows", feature = "test-support")),
        expect(dead_code, reason = "only the account flows' upkeep skips held rows")
    )]
    Skip,
}

/// Locks the rows of `keys` in key order, one primary-key lookup each, and returns those found,
/// read under their locks. A lookup by the whole primary key takes a record lock, whatever the
/// optimizer makes of the table's size, so no range and no other subject's row is locked; where
/// the row is gone since the caller read it, `MySQL` takes a gap lock at that key instead, held to
/// the end of the transaction, at the place in key order a take's insert would reach (so a take
/// only waits)
/// (`FOR UPDATE`, with `SKIP LOCKED` for [`WhenHeld::Skip`], on `PostgreSQL` and `MySQL`; `SQLite`
/// holds the writer lock). Key order is a take's order, so this never waits in a cycle with one.
async fn lock_rows(
    db: &impl InTransaction,
    mut keys: Vec<RowKey>,
    when_held: WhenHeld,
) -> Result<Vec<cooldown::Model>> {
    keys.sort_unstable();
    keys.dedup();
    let mut rows = Vec::with_capacity(keys.len());
    for key in &keys {
        let select = cooldown::Entity::find().filter(row_of(key));
        let locked = match when_held {
            WhenHeld::Wait => select.one_for_update(db).await,
            WhenHeld::Skip => select.one_for_update_skip_locked(db).await,
        }
        .map_err(database)?;
        if let Some(row) = locked.into_option() {
            rows.push(row.into_row());
        }
    }
    Ok(rows)
}

/// Deletes the rows of `keys`, one statement each by its whole primary key (a point lookup:
/// `MySQL` would scan a small table for a list of keys, locking every row it passes), and
/// returns how many it deleted. The caller holds their locks.
async fn delete_rows(db: &impl InTransaction, keys: &[RowKey]) -> Result<u64> {
    let mut removed = 0;
    for key in keys {
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR2: one allowance slot by its full primary key, under the lock the caller holds"
        )]
        let deleted = cooldown::Entity::delete_many()
            .filter(row_of(key))
            .exec(db)
            .await
            .map_err(database)?
            .rows_affected;
        removed += deleted;
    }
    Ok(removed)
}

/// The key of `row`.
fn key_of(row: &cooldown::Model) -> RowKey {
    (
        row.subject_digest.clone(),
        row.purpose.clone(),
        row.period_secs,
        row.slot,
    )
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
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
        )]
        let removed = cooldown::Entity::delete_many()
            .filter(cooldown::Column::SubjectDigest.eq(digest))
            .exec(&txn.transaction())
            .await
            .map_err(database)?;
        Ok(removed.rows_affected)
    }
}

#[cfg(test)]
mod tests;
