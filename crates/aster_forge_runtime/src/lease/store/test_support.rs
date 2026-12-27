//! Reads of the lease table for product tests (feature `test-support`).
//!
//! [`RuntimeLeaseDbStore::current_holder`] answers discovery: the unexpired holder only. A product
//! test that checks a takeover also needs the row as stored, expired or released, and its
//! timestamps (an expired takeover updates the row in place, so `created_at` identifies it).

use aster_forge_db::DbError;
use aster_forge_utils::reverse_dns::ReverseDns;
use chrono::{DateTime, Utc};
use sea_orm::EntityTrait;

use super::entity::Entity;
use super::{RuntimeLeaseDbStore, RuntimeLeaseStoreError, owner_from_model};
use crate::RuntimeLeaseOwner;

/// One lease row as [`RuntimeLeaseDbStore::find`] reads it (feature `test-support`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLeaseSnapshot {
    /// The stored owner, generation and expiry, whether or not the lease has expired or was
    /// released (a released lease expires at the Unix epoch).
    pub owner: RuntimeLeaseOwner,
    /// The last acquisition or renewal.
    pub last_renewed_at: DateTime<Utc>,
    /// When the row was first written; a takeover keeps it.
    pub created_at: DateTime<Utc>,
    /// The last write of the row.
    pub updated_at: DateTime<Utc>,
}

impl RuntimeLeaseSnapshot {
    /// Whether the lease was released: a release keeps the row and sets its expiry to the Unix
    /// epoch, the marker this reads.
    #[must_use]
    pub fn is_released(&self) -> bool {
        self.owner.expires_at == DateTime::<Utc>::UNIX_EPOCH
    }
}

/// Test support (feature `test-support`): enable the feature in `[dev-dependencies]` only.
impl RuntimeLeaseDbStore {
    /// The row of `lease_id` as stored, or `None` when the lease was never acquired. Unlike
    /// [`Self::current_holder`] it reads no clock and does not hide an expired or released
    /// lease. Reads through the store's connection, outside any transaction.
    ///
    /// # Errors
    ///
    /// [`RuntimeLeaseStoreError::StoredOwnerNotRuntimeId`] when the stored `owner_id` is not a
    /// runtime id (a row copied from the legacy table), and [`RuntimeLeaseStoreError::Database`]
    /// when the row cannot be read.
    pub async fn find(
        &self,
        lease_id: &ReverseDns,
    ) -> Result<Option<RuntimeLeaseSnapshot>, RuntimeLeaseStoreError> {
        let row = Entity::find_by_id(lease_id.as_str().to_owned())
            .one(&self.db)
            .await
            .map_err(DbError::from)?;
        row.map(|model| {
            Ok(RuntimeLeaseSnapshot {
                last_renewed_at: model.last_renewed_at,
                created_at: model.created_at,
                updated_at: model.updated_at,
                owner: owner_from_model(lease_id, &model)?,
            })
        })
        .transpose()
    }
}
