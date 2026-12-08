//! Reads of the cooldown table for product tests (feature `test-support`).

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

use aster_forge_db::DbError;

use super::{CooldownStore, CooldownSubject, Result, cooldown};
use crate::verification::VerificationPurpose;

/// Test support (feature `test-support`): enable the feature in `[dev-dependencies]` only.
impl CooldownStore {
    /// When the stored cooldown of `purpose` and `subject` ends (`available_at`: a start can
    /// succeed from then on), even after it passed: a test asserts the time a start stamped.
    /// `None` when no cooldown is stored: no row, a row [`Self::delete_expired`] removed, or the
    /// placeholder a refused multi-subject start left for a subject that never started (its
    /// `available_at` is the Unix epoch). Reads through the store's connection, outside any
    /// transaction.
    ///
    /// # Errors
    ///
    /// [`CooldownStoreError::Database`](super::CooldownStoreError::Database) when the query
    /// fails.
    pub async fn find(
        &self,
        purpose: &VerificationPurpose,
        subject: CooldownSubject<'_>,
    ) -> Result<Option<DateTime<Utc>>> {
        Ok(cooldown::Entity::find()
            .filter(cooldown::Column::Purpose.eq(purpose.as_str()))
            .filter(cooldown::Column::SubjectDigest.eq(self.key.digest(&subject.encode())))
            .one(&self.db)
            .await
            .map_err(DbError::from)?
            .map(|row| row.available_at)
            // A refused start's placeholder: this subject never cooled down.
            .filter(|available_at| *available_at != DateTime::UNIX_EPOCH))
    }
}
