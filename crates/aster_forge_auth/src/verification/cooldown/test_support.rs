//! Reads of the cooldown table for product tests (feature `test-support`).

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

use aster_forge_db::DbError;

use super::{CooldownStore, CooldownSubject, Result, cooldown};
use crate::verification::VerificationPurpose;

/// Test support (feature `test-support`): enable the feature in `[dev-dependencies]` only.
impl CooldownStore {
    /// When the cooldown of `purpose` and `subject` ends (`available_at`: a start can succeed
    /// from then on), or `None` when none was ever started for them. The stored end, even after
    /// it passed: a test asserts the time a start stamped. Reads through the store's connection,
    /// outside any transaction.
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
            .map(|row| row.available_at))
    }
}
