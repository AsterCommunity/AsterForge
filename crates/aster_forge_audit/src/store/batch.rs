//! Batches: the replay of accepted records and the atomic batch, folded by key and split into
//! chunks within the backend's bind-parameter limit.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::transaction::InTransaction;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, Iterable,
    QueryFilter, QuerySelect, TryInsertResult,
};

use super::create::{StoredAuditLog, UNSTAMPED, key_disappeared};
use super::entity::{Column, Entity};
use super::{
    AuditLogBatchError, AuditLogBatchOutcome, AuditLogCreate, AuditLogStoreError, AuditRecord,
    Result, database,
};

/// A validated batch: one entry per distinct key, in the order of each key's first request.
pub(super) struct StoredBatch {
    pub(super) entries: Vec<StoredAuditLog>,
}

impl StoredBatch {
    /// Folds validated entries repeating a key: the same content is one entry (the first one's
    /// time is kept), a different content is a conflict. Nothing touches the database.
    pub(super) fn new(stored: impl IntoIterator<Item = Result<StoredAuditLog>>) -> Result<Self> {
        let stored = stored.into_iter();
        let mut entries: Vec<StoredAuditLog> = Vec::with_capacity(stored.size_hint().0);
        let mut digests = HashMap::with_capacity(stored.size_hint().0);
        for entry in stored {
            let entry = entry?;
            match digests.get(entry.request.idempotency_key.as_str()) {
                Some(digest) if digest == &entry.digest => {}
                Some(_) => return Err(AuditLogStoreError::IdempotencyConflict),
                None => {
                    digests.insert(
                        entry.request.idempotency_key.as_str().to_owned(),
                        entry.digest,
                    );
                    entries.push(entry);
                }
            }
        }
        Ok(Self { entries })
    }

    /// A replay: each record dated with the time the writer accepted it.
    pub(super) fn of_records(records: &[AuditRecord]) -> Result<Self> {
        Self::new(records.iter().cloned().map(AuditRecord::into_stored))
    }

    /// An atomic batch: every request validated, dated later chunk by chunk.
    pub(super) fn of_requests(requests: Vec<AuditLogCreate>) -> Result<Self> {
        Self::new(
            requests
                .into_iter()
                .map(|request| request.into_stored(UNSTAMPED)),
        )
    }

    pub(super) fn outcome(&self) -> AuditLogBatchOutcome {
        AuditLogBatchOutcome {
            // A `usize` always fits a `u64` on the platforms Forge supports; saturate regardless.
            entries: u64::try_from(self.entries.len()).unwrap_or(u64::MAX),
        }
    }

    /// The entries split into statements `backend` accepts: each chunk's multi-row insert binds
    /// one value per column and row, and its read-back one value per key, both within
    /// [`aster_forge_db::bind_limit`].
    pub(super) fn into_chunks(self, backend: DatabaseBackend) -> Vec<Vec<StoredAuditLog>> {
        // Every column but `id` is bound per row; counting them all stays on the safe side.
        let columns = NonZeroUsize::new(Column::iter().count()).unwrap_or(NonZeroUsize::MIN);
        let rows = aster_forge_db::bind_limit::items_per_statement(backend, columns).get();
        let mut chunks = Vec::with_capacity(self.entries.len().div_ceil(rows));
        let mut chunk = Vec::with_capacity(rows.min(self.entries.len()));
        for entry in self.entries {
            if chunk.len() == rows {
                chunks.push(std::mem::take(&mut chunk));
            }
            chunk.push(entry);
        }
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
        chunks
    }
}

/// How a chunk's rows are dated: each with its record's own time (a replay), or all with one
/// reading of the store's clock taken right before the chunk's insert (an atomic batch).
#[derive(Clone, Copy)]
pub(super) enum Dating<'c> {
    Recorded,
    Clock(&'c Clock),
}

/// Validates `records`, then inserts and checks them in one transaction on the store's
/// connection, in as many statements as the backend's bind-parameter limit needs: all of them or
/// none. The writer stores each of its chunks this way.
pub(crate) async fn create_rows(
    db: &DatabaseConnection,
    records: &[AuditRecord],
) -> Result<AuditLogBatchOutcome> {
    let batch = StoredBatch::of_records(records)?;
    let outcome = batch.outcome();
    if batch.entries.is_empty() {
        return Ok(outcome);
    }
    let inserted = aster_forge_db::transaction::with_transaction(db, async move |txn| {
        store_chunks(txn, batch, Dating::Recorded).await
    })
    .await?;
    log_stored(outcome, inserted);
    Ok(outcome)
}

/// An atomic batch in the product's transaction: the chunks run directly in it, since a lent
/// transaction can't begin a savepoint.
pub(super) async fn create_rows_in(
    txn: &impl InTransaction,
    requests: Vec<AuditLogCreate>,
    clock: &Clock,
) -> Result<AuditLogBatchOutcome> {
    let batch = StoredBatch::of_requests(requests)?;
    let outcome = batch.outcome();
    let inserted = store_chunks(txn, batch, Dating::Clock(clock)).await?;
    log_stored(outcome, inserted);
    Ok(outcome)
}

/// Every chunk of `batch` within the backend's bind-parameter limit, on `txn`. Returns how many
/// rows the inserts wrote, where the backend tells ([`store_chunk`]).
async fn store_chunks<C>(txn: &C, batch: StoredBatch, dating: Dating<'_>) -> Result<Option<u64>>
where
    C: ConnectionTrait,
{
    let mut inserted = Some(0_u64);
    for chunk in batch.into_chunks(txn.get_database_backend()) {
        let written = store_chunk(txn, chunk, dating).await?;
        inserted = inserted
            .zip(written)
            .map(|(sum, rows)| sum.saturating_add(rows));
    }
    Ok(inserted)
}

/// A stored batch, at DEBUG: its distinct entries and how many of them an earlier attempt had
/// already stored, where the backend tells (`MySQL` does not). Never a record value or a key.
fn log_stored(outcome: AuditLogBatchOutcome, inserted: Option<u64>) {
    let already_present = inserted.map(|inserted| outcome.entries.saturating_sub(inserted));
    aster_forge_logging::debug!(
        entries = outcome.entries,
        already_present,
        "audit log batch stored"
    );
}

/// Validates `records`, then stores them chunk by chunk, each chunk in its own transaction on
/// `db`, so a failure keeps every chunk committed before it.
pub(super) async fn create_rows_in_chunks(
    db: &DatabaseConnection,
    records: Vec<AuditRecord>,
) -> std::result::Result<AuditLogBatchOutcome, AuditLogBatchError> {
    let batch = match StoredBatch::of_records(&records) {
        Ok(batch) => batch,
        Err(error) => {
            return Err(AuditLogBatchError {
                error,
                unconfirmed: records,
            });
        }
    };
    let outcome = batch.outcome();
    let mut confirmed = HashSet::new();
    let mut inserted = Some(0_u64);
    for chunk in batch.into_chunks(db.get_database_backend()) {
        let keys: Vec<String> = chunk
            .iter()
            .map(|entry| entry.request.idempotency_key.as_str().to_owned())
            .collect();
        let stored = aster_forge_db::transaction::with_transaction(db, async move |txn| {
            store_chunk(txn, chunk, Dating::Recorded).await
        })
        .await;
        match stored {
            Ok(written) => {
                inserted = inserted
                    .zip(written)
                    .map(|(sum, rows)| sum.saturating_add(rows));
            }
            Err(error) => {
                let unconfirmed = records
                    .into_iter()
                    .filter(|record| !confirmed.contains(record.request().idempotency_key.as_str()))
                    .collect();
                return Err(AuditLogBatchError { error, unconfirmed });
            }
        }
        confirmed.extend(keys);
    }
    log_stored(outcome, inserted);
    Ok(outcome)
}

/// One multi-row `INSERT ... ON CONFLICT DO NOTHING`, then, unless the insert wrote every entry,
/// one locking read of the digest stored under every key of the chunk, each compared with its
/// request's. Returns how many rows the insert wrote, or `None` on `MySQL`, whose count includes
/// skipped duplicates, so it always reads.
async fn store_chunk<C>(
    txn: &C,
    chunk: Vec<StoredAuditLog>,
    dating: Dating<'_>,
) -> Result<Option<u64>>
where
    C: ConnectionTrait,
{
    // An atomic batch reads the clock once, before the insert, rather than stamping each row
    // after it as `create_row` does: telling which rows a multi-row insert wrote takes
    // `RETURNING`, which `MySQL` lacks. The reading can precede the insert by the wait for
    // another transaction inserting one of the same keys; `created_at` has no expiry semantics,
    // so that only moves the recorded time.
    let created_at = match dating {
        Dating::Recorded => None,
        Dating::Clock(clock) => Some(
            clock
                .now_unlocked(WaitBound::RowLocksOf(
                    "transactions inserting the same audit log keys",
                ))
                .map_err(AuditLogStoreError::Clock)?,
        ),
    };
    let mut digests = HashMap::with_capacity(chunk.len());
    let mut models = Vec::with_capacity(chunk.len());
    for entry in chunk {
        digests.insert(
            entry.request.idempotency_key.as_str().to_owned(),
            entry.digest,
        );
        let entry = match created_at {
            Some(created_at) => StoredAuditLog {
                created_at,
                ..entry
            },
            None => entry,
        };
        models.push(entry.into_active_model());
    }
    // `MySQL`'s driver counts a skipped duplicate as an affected row, so the count says nothing
    // there.
    let written = Entity::insert_many(models)
        .on_conflict_do_nothing_on([Column::IdempotencyKey])
        .exec_without_returning(txn)
        .await
        .map_err(database)?;
    let written = match written {
        TryInsertResult::Inserted(rows) => rows,
        // Every row of the chunk was a conflict, or there was no row to insert.
        TryInsertResult::Conflicted | TryInsertResult::Empty => 0,
    };
    let inserted = (txn.get_database_backend() != DatabaseBackend::MySql).then_some(written);
    // A batch holds each key once (`StoredBatch::new`), so as many rows as entries means no key
    // was taken: every key holds the row this transaction just wrote.
    if inserted.is_some_and(|rows| u64::try_from(digests.len()) == Ok(rows)) {
        return Ok(inserted);
    }
    // A locking read, as in `already_present`: the latest committed rows, not a snapshot.
    let stored: Vec<(String, Vec<u8>)> = Entity::find()
        .select_only()
        .column(Column::IdempotencyKey)
        .column(Column::RequestDigest)
        .filter(Column::IdempotencyKey.is_in(digests.keys().map(String::as_str)))
        .lock_shared()
        .into_tuple()
        .all(txn)
        .await
        .map_err(database)?;
    let mut found = 0_usize;
    for (key, digest) in stored {
        // The key column is unique, so each key comes back at most once.
        let Some(expected) = digests.get(&key) else {
            continue;
        };
        if digest.as_slice() != expected.as_slice() {
            return Err(AuditLogStoreError::IdempotencyConflict);
        }
        found += 1;
    }
    if found != digests.len() {
        return Err(key_disappeared());
    }
    Ok(inserted)
}
