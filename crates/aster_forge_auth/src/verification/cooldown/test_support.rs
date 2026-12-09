//! Reads of the cooldown table for product tests (feature `test-support`).

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

use aster_forge_db::DbError;

use super::{CooldownStore, CooldownSubject, Result, cooldown};
use crate::verification::VerificationPurpose;

/// One taken slot of an allowance window, as [`CooldownStore::slots`] reads it (feature
/// `test-support`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllowanceSlotSnapshot {
    /// The window's period in seconds: windows are named by their period.
    pub period_secs: u32,
    /// The slot's number within the window, from 0.
    pub slot: u16,
    /// When the slot is free again, even after it passed: a test asserts the time a take
    /// stamped.
    pub available_at: DateTime<Utc>,
}

/// Test support (feature `test-support`): enable the feature in `[dev-dependencies]` only.
impl CooldownStore {
    /// The slots of `purpose` and `subject` a take has used, by period and slot number, whether
    /// or not they are free again by now. A free placeholder a take left (`available_at` at the
    /// Unix epoch) is not listed, nor a row [`Self::delete_expired`] removed. Reads through the
    /// store's connection, outside any transaction.
    ///
    /// # Errors
    ///
    /// [`CooldownStoreError::Database`](super::CooldownStoreError::Database) when the query
    /// fails.
    pub async fn slots(
        &self,
        purpose: &VerificationPurpose,
        subject: CooldownSubject<'_>,
    ) -> Result<Vec<AllowanceSlotSnapshot>> {
        Ok(cooldown::Entity::find()
            .filter(cooldown::Column::Purpose.eq(purpose.as_str()))
            .filter(cooldown::Column::SubjectDigest.eq(self.key.digest(&subject.encode())))
            .order_by_asc(cooldown::Column::PeriodSecs)
            .order_by_asc(cooldown::Column::Slot)
            .all(&self.db)
            .await
            .map_err(DbError::from)?
            .into_iter()
            // A free placeholder: no take used this slot.
            .filter(|row| row.available_at != DateTime::UNIX_EPOCH)
            .map(|row| AllowanceSlotSnapshot {
                period_secs: u32::try_from(row.period_secs).unwrap_or(0),
                slot: u16::try_from(row.slot).unwrap_or(0),
                available_at: row.available_at,
            })
            .collect())
    }
}
