//! Database-backed mail outbox (`aster_forge_mail_outbox`) and dispatch store.
//!
//! Aster products share the same mail outbox persistence mechanics: enqueue a
//! rendered-template payload (optionally delayed and superseding older unsent
//! rows of the same purpose and recipient), claim due rows, move failed
//! deliveries to retry or failed, clear sensitive payload JSON after terminal
//! states, and count active rows. Products still own template rendering, audit
//! records, and the business context that creates outbox rows.
//!
//! # Supersession invariants
//!
//! Rows enqueued with [`aster_forge_mail::MailSupersede::ReplaceUnsent`] carry a
//! [`aster_forge_mail::MailSupersedeKey`] (template code plus normalized recipient). Among rows
//! with one key, the row with the highest id is the only one that may be sent,
//! unless an older row was already claimed before the newer one committed:
//!
//! - enqueue moves every older pending or retry row with the key to
//!   `superseded` in the caller's transaction (a fenced update, so a row a
//!   dispatcher claimed first stays claimed and is sent);
//! - the dispatcher claims a keyed row with one fenced `UPDATE` whose condition
//!   includes "no newer row with this key exists", so a newer row committed at
//!   any point before the claim statement blocks it, even when the two
//!   enqueues could not see each other's uncommitted rows. A refused row is
//!   then moved to `superseded` by a fenced update with the opposite
//!   condition. Decision and state change are one statement each; there is no
//!   check-then-act window.
//!
//! A processing row with a fresh claim is in flight and is never touched. A
//! processing row whose claim went stale never recorded a send; when a newer
//! row with its key exists, the claim path supersedes it instead of
//! reclaiming it, so an outdated mail is not delivered after the new one.
//! Without a newer row it is reclaimed as before. Enqueue locks the rows it
//! supersedes before inserting, the same order as the claim, so the two only
//! wait on each other; a claim that still hits a deadlock or lock timeout is
//! skipped and retried on the next pass.

pub(crate) mod store;
pub use store::{
    MailOutboxClaimFence, MailOutboxCreate, MailOutboxDbStore, MailOutboxEnqueued,
    MailOutboxMessage, enqueue_mail_in,
};

/// Test support: the entity's create statement, for the schema-equals-entity check in
/// `aster_forge_db_migration`. The entity itself stays crate-private.
#[cfg(feature = "test-support")]
#[doc(hidden)]
#[must_use]
pub fn entity_create_statement(
    backend: sea_orm::DatabaseBackend,
) -> sea_orm::sea_query::TableCreateStatement {
    sea_orm::Schema::new(backend).create_table_from_entity(store::Entity)
}

#[cfg(test)]
mod tests;
