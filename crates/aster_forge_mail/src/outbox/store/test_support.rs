//! Reads of the outbox for product tests (feature `test-support`).
//!
//! Production code reads the outbox only through its intent APIs (`create_in`'s outcome,
//! `count_active`, the rows the dispatcher hands to delivery). A product test also needs to
//! inspect what a flow queued, or what a dispatch pass left behind, without reaching for the
//! crate-private table. Both reads return the [`MailOutboxEntry`] every other path returns.

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

use super::entity::{Column, Entity};
use super::{MailOutboxEntry, MailOutboxStore, Result, database};
use crate::MailTemplateCode;

/// Test support (feature `test-support`): enable the feature in `[dev-dependencies]` only.
impl MailOutboxStore {
    /// The row with `id`, in whatever state dispatch left it: its `status`, `attempt_count`,
    /// `last_error`, and `payload_json`, which is [`StoredMailPayload::CLEARED_JSON`] once the
    /// row is sent or failed.
    ///
    /// Reads through the store's connection, outside any transaction.
    ///
    /// [`StoredMailPayload::CLEARED_JSON`]: crate::StoredMailPayload::CLEARED_JSON
    ///
    /// # Errors
    ///
    /// [`MailOutboxStoreError::Database`](super::MailOutboxStoreError::Database) when the query
    /// fails, or when the stored row breaks a column's rules (a template code or key written
    /// outside the store).
    pub async fn find(&self, id: i64) -> Result<Option<MailOutboxEntry>> {
        Ok(Entity::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(database)?
            .map(MailOutboxEntry::from))
    }

    /// The most recently queued row (the highest id) whose template code is one of `templates`,
    /// whatever its status, or `None` when no row has one of them (or `templates` is empty).
    ///
    /// A test reads the mail a flow just queued (a verification link, an invitation) from it.
    /// The status is not filtered: check `status` or `payload_json` on the entry, so that a mail
    /// already sent (payload cleared) is never mistaken for an older pending one.
    ///
    /// Reads through the store's connection, outside any transaction.
    ///
    /// # Errors
    ///
    /// As [`Self::find`].
    pub async fn find_latest(
        &self,
        templates: &[MailTemplateCode],
    ) -> Result<Option<MailOutboxEntry>> {
        if templates.is_empty() {
            return Ok(None);
        }
        Ok(Entity::find()
            .filter(Column::TemplateCode.is_in(templates.iter().cloned()))
            .order_by_desc(Column::Id)
            .one(&self.db)
            .await
            .map_err(database)?
            .map(MailOutboxEntry::from))
    }
}
