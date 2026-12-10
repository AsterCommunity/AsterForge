//! Writes that bypass the store's rules, for product tests (feature `test-support`).

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

use super::entity::{Column, Entity};
use super::{Result, SystemConfigStore, database, key_not_found};

/// Test support (feature `test-support`): enable the feature in `[dev-dependencies]` only.
impl SystemConfigStore {
    /// Deletes the row with `key`, a system row included, through the store's connection: a
    /// test simulating a row lost outside the product (a setup lock row a fail-closed path
    /// depends on). Production deletes go through
    /// [`Self::delete_custom_in`], which refuses system rows; [`Self::ensure_defaults`] seeds a
    /// deleted system row again.
    ///
    /// # Errors
    ///
    /// [`SystemConfigStoreError::KeyNotFound`](super::SystemConfigStoreError::KeyNotFound) when
    /// no row has the key (compared byte for byte), and
    /// [`SystemConfigStoreError::Database`](super::SystemConfigStoreError::Database) when the
    /// statement fails.
    pub async fn delete_any(&self, key: &str) -> Result<()> {
        #[expect(
            clippy::disallowed_methods,
            reason = "test support: removes one row by its key to set up a test, never in a product's own code"
        )]
        let deleted = Entity::delete_many()
            .filter(Column::Key.eq(key))
            .exec(&self.db)
            .await
            .map_err(database)?
            .rows_affected;
        if deleted == 0 {
            return Err(key_not_found(key));
        }
        Ok(())
    }
}
