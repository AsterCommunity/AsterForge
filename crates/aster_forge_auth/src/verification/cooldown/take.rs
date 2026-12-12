//! Taking an allowance's slots, all or nothing, and clearing them.

use std::time::Duration;

use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::time::{TimestampProblem, storable};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait as _, Condition, EntityTrait as _, QueryFilter as _, QuerySelect as _};

use super::error::{CooldownField, Result, invalid};
use super::{
    Allowance, AllowanceDecision, CooldownStore, CooldownStoreError, CooldownSubject, RowKey,
    SlotKey, WhenHeld, cooldown, database, delete_rows, digests_of, ensure_locked, key_of,
    lock_rows, slot_row, wait_secs,
};
use crate::AuthTxn;
use crate::stage::{Cooldown, Holder};
use crate::verification::{VerificationFieldProblem, VerificationPurpose};

/// One window of one subject, as read under its slots' locks: its period, and its slot that is
/// free first (the earliest `available_at`, the lowest number on a tie).
struct WindowState<'a> {
    key: SlotKey<'a>,
    period_secs: i32,
    free_at: DateTime<Utc>,
}

impl CooldownStore {
    /// Takes one slot of every window of `allowance` for every subject in `subjects`, for
    /// `purpose`, all or nothing: when each window of each subject has a free slot (one whose
    /// `available_at` is not after now), the earliest free one of each is held until
    /// `now + its period` and the answer is [`AllowanceDecision::Taken`]; when any has none,
    /// no slot moves and the answer is [`AllowanceDecision::UsedUp`] with the longest wait. A
    /// window of `count` per `period` taken at `t0` and since refuses the `count + 1`-th take
    /// through `t0 + period - 1` and admits it at `t0 + period`.
    ///
    /// It ensures and locks every slot of the call (subjects × the windows' counts) in key order
    /// (digest, period, slot), so concurrent takes over overlapping subject sets, listed in any
    /// order, queue instead of deadlocking; then it reads the clock. A subject listed twice
    /// counts once. Call it before issuing what it guards, in the same transaction: returning an
    /// error from the callback afterwards rolls the take back.
    ///
    /// **The order covers one call.** Rows stay locked until the transaction ends, so a second
    /// call in the same transaction locks its rows after the first call's. Pass every subject of
    /// one decision in one call. When a flow needs separate decisions, make the calls in the same
    /// order in every transaction. An email change makes three: the account's allowance, then
    /// the pair of the account and the new address (both refuse with an error from the callback,
    /// which also rolls back the first call's take), then the new address's (which only skips the
    /// mail). Two transactions that take overlapping rows in opposite orders across calls
    /// can deadlock: `PostgreSQL` and `MySQL` then abort one, whose call fails with
    /// [`CooldownStoreError::Database`], a retryable deadlock (`DbError::is_retryable`); retry the
    /// whole transaction call. `SQLite` serializes write transactions and does not deadlock here.
    ///
    /// # Errors
    ///
    /// [`CooldownStoreError::InvalidEntry`] for no subjects (field
    /// [`super::CooldownField::Subjects`]); [`CooldownStoreError::AccountNotHeld`] for an account
    /// subject, alone or in a pair, the transaction does not hold, before anything is written;
    /// [`CooldownStoreError::Clock`] and [`CooldownStoreError::Database`]. Return the error from
    /// the callback so the transaction rolls back; a timeout around this call too (see the
    /// type's docs).
    pub async fn try_take_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Cooldown, H>,
        purpose: &VerificationPurpose,
        subjects: &[CooldownSubject<'_>],
        allowance: &Allowance,
    ) -> Result<AllowanceDecision> {
        let digests = digests_of(&self.key, subjects, txn.held_account())?;
        let keys: Vec<SlotKey<'_>> = digests
            .iter()
            .flat_map(|digest| {
                allowance.windows().iter().flat_map(move |window| {
                    (0..window.count().get::<i16>()).map(move |slot| SlotKey {
                        digest,
                        period_secs: window.period().get::<i32>(),
                        slot,
                    })
                })
            })
            .collect();
        let db = &txn.transaction();
        let (windows, now) = self.lock_slots(db, purpose, &keys).await?;
        if let Some(retry_after) = longest_wait(&windows, now) {
            let decision = AllowanceDecision::UsedUp { retry_after };
            aster_forge_logging::debug!(
                purpose = purpose.as_str(),
                decision = decision.as_str(),
                retry_after_ms = u64::try_from(retry_after.as_millis()).unwrap_or(u64::MAX),
                "verification allowance decided"
            );
            return Ok(decision);
        }
        for window in &windows {
            // Past the last representable time is past the last storable one too.
            let free_again = now
                .checked_add_signed(TimeDelta::seconds(i64::from(window.period_secs)))
                .ok_or(TimestampProblem::AfterYear9999)
                .and_then(storable)
                .map_err(CooldownStoreError::Clock)?;
            hold_slot(db, purpose, window.key, free_again).await?;
        }
        aster_forge_logging::debug!(
            purpose = purpose.as_str(),
            decision = AllowanceDecision::Taken.as_str(),
            "verification allowance decided"
        );
        Ok(AllowanceDecision::Taken)
    }

    /// Ensures and locks the slots of `keys`, in their order (key order), reads the clock after
    /// the last lock, and returns each window's state as read under the locks, with the reading.
    async fn lock_slots<'k>(
        &self,
        db: &impl InTransaction,
        purpose: &VerificationPurpose,
        keys: &[SlotKey<'k>],
    ) -> Result<(Vec<WindowState<'k>>, DateTime<Utc>)> {
        // An allowance has a window of at least one slot and a take at least one subject, so
        // the last ensure is the witness the clock reads after, once every slot is locked.
        let Some((last, earlier)) = keys.split_last() else {
            return Err(invalid(
                CooldownField::Subjects,
                VerificationFieldProblem::Empty,
            ));
        };
        let mut rows = Vec::with_capacity(keys.len());
        for key in earlier {
            rows.push(ensure_locked(db, purpose, *key).await?.into_row());
        }
        let all_locked = ensure_locked(db, purpose, *last).await?;
        let now = self
            .clock
            .now(&all_locked)
            .map_err(CooldownStoreError::Clock)?;
        rows.push(all_locked.into_row());

        let mut windows: Vec<WindowState<'k>> = Vec::new();
        for (key, row) in keys.iter().zip(rows) {
            match windows.last_mut() {
                Some(window)
                    if window.key.digest == key.digest && window.period_secs == key.period_secs =>
                {
                    if row.available_at < window.free_at {
                        window.key = *key;
                        window.free_at = row.available_at;
                    }
                }
                _ => windows.push(WindowState {
                    key: *key,
                    period_secs: key.period_secs,
                    free_at: row.available_at,
                }),
            }
        }
        Ok((windows, now))
    }

    /// Frees every slot of `purpose` for `subjects`, of every window: the next take finds them
    /// free ("using a link, or a change of the account's address, clears that purpose's
    /// allowance"). Returns how many slot rows it deleted.
    ///
    /// It reads the subjects' slot rows, then locks them in key order like a take (one
    /// primary-key lookup each: a record lock, or on `MySQL` a gap lock at a key whose row is gone
    /// since the read; waiting for a take that holds one), and
    /// deletes by primary key those it locked. So it never waits in a cycle with a take, and a
    /// take of the same rows that comes later waits and then finds them free. Which takes it
    /// orders against depends on the subject:
    ///
    /// - an account, alone or in a pair, needs the account held: every take for that account
    ///   holds it too, so the clear is ordered against all of them (lock the account as the
    ///   transaction's first statement, so `MySQL`'s snapshot of the read is current);
    /// - a flow is ordered by the lock the product holds for it (the `Flow` stage, before
    ///   `Cooldown`);
    /// - an address alone is ordered only by its rows: a concurrent take that adds a slot row
    ///   the read did not see keeps that slot.
    ///
    /// # Errors
    ///
    /// As [`Self::try_take_in`], without `Clock`.
    pub async fn clear_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Cooldown, H>,
        purpose: &VerificationPurpose,
        subjects: &[CooldownSubject<'_>],
    ) -> Result<u64> {
        let digests = digests_of(&self.key, subjects, txn.held_account())?;
        let db = &txn.transaction();
        let keys: Vec<RowKey> = cooldown::Entity::find()
            .select_only()
            .column(cooldown::Column::SubjectDigest)
            .column(cooldown::Column::Purpose)
            .column(cooldown::Column::PeriodSecs)
            .column(cooldown::Column::Slot)
            .filter(
                Condition::all()
                    .add(cooldown::Column::Purpose.eq(purpose.as_str()))
                    .add(cooldown::Column::SubjectDigest.is_in(digests.iter().map(String::as_str))),
            )
            .into_tuple()
            .all(db)
            .await
            .map_err(database)?;
        aster_forge_db::pause_point!("verification_cooldowns.clear_read");
        let locked = lock_rows(db, keys, WhenHeld::Wait).await?;
        let keys: Vec<RowKey> = locked.iter().map(key_of).collect();
        let removed = delete_rows(db, &keys).await?;
        aster_forge_logging::debug!(
            purpose = purpose.as_str(),
            cleared = removed,
            "verification allowance cleared"
        );
        Ok(removed)
    }
}

/// The longest wait among the windows without a free slot at `now`, each rounded up to whole
/// seconds and clamped to `1..=` its period (stored times minus a reading are longer than the
/// period after the clock stepped back); `None` when every window has a free slot.
fn longest_wait(windows: &[WindowState<'_>], now: DateTime<Utc>) -> Option<Duration> {
    windows
        .iter()
        .filter(|window| window.free_at > now)
        .map(|window| {
            let most = u64::try_from(window.period_secs).unwrap_or(1).max(1);
            wait_secs(window.free_at.signed_duration_since(now))
                .map_or(most, |secs| secs.clamp(1, most))
        })
        .max()
        .map(Duration::from_secs)
}

/// Holds the slot `key` of `purpose`, by its full primary key, until `free_again`. #543's
/// one-row exemption: [`CooldownStore::try_take_in`] runs it on a slot `lock_slots` locked, in
/// the call's key order, so it locks no other row.
async fn hold_slot(
    db: &impl InTransaction,
    purpose: &VerificationPurpose,
    key: SlotKey<'_>,
    free_again: DateTime<Utc>,
) -> Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one cooldown slot by its full primary key, under the row lock `lock_slots` took in key order"
    )]
    let update = cooldown::Entity::update_many();
    update
        .col_expr(cooldown::Column::AvailableAt, Expr::value(free_again))
        .filter(slot_row(purpose, key))
        .exec(db)
        .await
        .map_err(database)?;
    Ok(())
}
