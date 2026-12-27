//! Batches: the replay of accepted records and the atomic batch, folded by key and split into
//! chunks one statement can carry.
//!
//! A key that belongs to a different entry fails an atomic batch, which its product rolls back. A
//! replay has no one to refuse, and would fail the same way forever, so it stores the entry under
//! [`derived_key`] instead (#457).

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;

use aster_forge_crypto::Sha256Hasher;
use aster_forge_db::DbError;
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock::LockingSelect as _;
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::idempotency_key::IdempotencyKey;
use sea_orm::{
    ColumnTrait, DatabaseBackend, DatabaseConnection, EntityTrait, Iterable, QueryFilter,
    TryInsertResult,
};

use super::create::{StoredAuditLog, UNSTAMPED, key_disappeared};
use super::digest::REQUEST_DIGEST_BYTES;
use super::entity::{Column, Entity};
use super::{
    AuditLogBatchError, AuditLogBatchOutcome, AuditLogCreate, AuditLogStoreError, AuditRecord,
    Result, database,
};

/// An idempotency key and the digest of the content it came with.
type Claim = (String, [u8; REQUEST_DIGEST_BYTES]);

/// A validated batch: one entry per distinct key and content, in the order of their first request.
pub(super) struct StoredBatch {
    pub(super) entries: Vec<StoredAuditLog>,
    /// The entry of each request.
    entry_of: Vec<usize>,
    key_conflicts: u64,
}

impl StoredBatch {
    /// Folds validated entries repeating a key with the same content (the first one's time is
    /// kept). An entry whose key belongs to another content, in the batch or in `taken`, gets the
    /// [`derived_key`]. Nothing touches the database.
    fn new(
        stored: impl IntoIterator<Item = Result<StoredAuditLog>>,
        taken: &HashSet<Claim>,
    ) -> Result<Self> {
        let stored = stored.into_iter();
        let mut batch = Self {
            entries: Vec::with_capacity(stored.size_hint().0),
            entry_of: Vec::with_capacity(stored.size_hint().0),
            key_conflicts: 0,
        };
        let mut folded: HashMap<Claim, usize> = HashMap::with_capacity(stored.size_hint().0);
        let mut owners: HashMap<String, [u8; REQUEST_DIGEST_BYTES]> =
            HashMap::with_capacity(stored.size_hint().0);
        for entry in stored {
            let mut entry = entry?;
            let mut claim = (
                entry.request.idempotency_key.as_str().to_owned(),
                entry.digest,
            );
            if let Some(index) = folded.get(&claim) {
                batch.entry_of.push(*index);
                continue;
            }
            folded.insert(claim.clone(), batch.entries.len());
            let mut conflicts = false;
            while taken.contains(&claim) || owners.get(&claim.0).is_some_and(|d| *d != claim.1) {
                conflicts = true;
                entry.request.idempotency_key = derived_key(&claim)?;
                entry
                    .request
                    .idempotency_key
                    .as_str()
                    .clone_into(&mut claim.0);
            }
            batch.key_conflicts = batch.key_conflicts.saturating_add(u64::from(conflicts));
            owners.insert(claim.0, claim.1);
            batch.entry_of.push(batch.entries.len());
            batch.entries.push(entry);
        }
        Ok(batch)
    }

    /// A replay: each record dated with the time the writer accepted it.
    pub(super) fn of_records(records: &[AuditRecord], taken: &HashSet<Claim>) -> Result<Self> {
        Self::new(records.iter().cloned().map(AuditRecord::into_stored), taken)
    }

    /// An atomic batch: every request validated, dated later chunk by chunk.
    pub(super) fn of_requests(requests: Vec<AuditLogCreate>) -> Result<Self> {
        let batch = Self::new(
            requests
                .into_iter()
                .map(|request| request.into_stored(UNSTAMPED)),
            &HashSet::new(),
        )?;
        if batch.key_conflicts > 0 {
            return Err(AuditLogStoreError::IdempotencyConflict);
        }
        Ok(batch)
    }

    pub(super) fn outcome(&self) -> AuditLogBatchOutcome {
        AuditLogBatchOutcome {
            // A `usize` always fits a `u64` on the platforms Forge supports; saturate regardless.
            entries: u64::try_from(self.entries.len()).unwrap_or(u64::MAX),
            key_conflicts: self.key_conflicts,
        }
    }

    /// The entries split into chunks of at most `rows`.
    pub(super) fn into_chunks(self, rows: NonZeroUsize) -> Vec<Vec<StoredAuditLog>> {
        let mut entries = self.entries.into_iter();
        std::iter::from_fn(|| {
            let chunk: Vec<_> = entries.by_ref().take(rows.get()).collect();
            (!chunk.is_empty()).then_some(chunk)
        })
        .collect()
    }
}

/// The most bytes one row adds to a `MySQL` statement: every text at its limit in four-byte
/// characters, the fixed-size values, and each of the 13 values' type and length.
const LARGEST_ROW_BYTES: u64 = {
    let characters = super::AUDIT_LOG_ACTION_MAX_CHARACTERS
        + super::AUDIT_LOG_ENTITY_TYPE_MAX_CHARACTERS
        + super::AUDIT_LOG_ENTITY_NAME_MAX_CHARACTERS
        + super::AUDIT_LOG_IP_ADDRESS_MAX_CHARACTERS
        + super::AUDIT_LOG_USER_AGENT_MAX_CHARACTERS
        + super::AUDIT_LOG_TRUNCATED_MAX_CHARACTERS;
    let fixed = IdempotencyKey::MAX_BYTES + REQUEST_DIGEST_BYTES + 4 * 16 + 13 * 11;
    (4 * characters + super::AUDIT_LOG_DETAILS_MAX_BYTES + fixed) as u64
};
/// What a `MySQL` statement carries besides its rows.
const STATEMENT_BYTES: u64 = 1024;
/// The smallest `max_allowed_packet` that fits any one row.
pub(super) const MIN_ALLOWED_PACKET: u64 = LARGEST_ROW_BYTES + STATEMENT_BYTES;

/// The rows one multi-row insert may have, whatever they hold: it binds one value per column and
/// row ([`aster_forge_db::bind_limit`]), and on `MySQL` must fit `max_allowed_packet`.
pub(super) fn rows_per_statement(
    backend: DatabaseBackend,
    max_allowed_packet: Option<u64>,
) -> NonZeroUsize {
    // Every column but `id` is bound per row; counting them all stays on the safe side.
    let columns = NonZeroUsize::new(Column::iter().count()).unwrap_or(NonZeroUsize::MIN);
    let bound = aster_forge_db::bind_limit::items_per_statement(backend, columns);
    let Some(packet) = max_allowed_packet else {
        return bound;
    };
    let rows = packet.saturating_sub(STATEMENT_BYTES) / LARGEST_ROW_BYTES;
    let rows = usize::try_from(rows).unwrap_or(usize::MAX);
    NonZeroUsize::new(rows).map_or(NonZeroUsize::MIN, |rows| rows.min(bound))
}

/// The stored key an entry whose own key belongs to another content is written under: the same
/// for every attempt, so a retry finds the row an unconfirmed attempt stored.
pub(super) fn derived_key_text(key: &str, digest: &[u8; REQUEST_DIGEST_BYTES]) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher
        .update(b"com.astercosm.forge.audit/conflict-key/v1")
        .update_framed(key.as_bytes())
        .update(digest);
    format!("conflict:{}", hasher.finalize_hex())
}

/// [`derived_key_text`] as an idempotency key.
#[expect(
    clippy::map_err_ignore,
    reason = "`conflict:` and 64 hex digits always parse; the parse error has nothing to add to the conflict"
)]
fn derived_key((key, digest): &Claim) -> Result<IdempotencyKey> {
    // `conflict:` and 64 hex digits are a valid key.
    IdempotencyKey::parse(&derived_key_text(key, digest))
        .map_err(|_| AuditLogStoreError::IdempotencyConflict)
}

/// Why a chunk was not stored; never leaves this module.
enum ChunkError {
    /// Stored rows hold these keys with other contents.
    Taken(Vec<Claim>),
    Store(AuditLogStoreError),
}

impl std::fmt::Display for ChunkError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Taken(_) => formatter.write_str("audit log idempotency keys are taken"),
            Self::Store(error) => error.fmt(formatter),
        }
    }
}

impl From<AuditLogStoreError> for ChunkError {
    fn from(error: AuditLogStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<DbError> for ChunkError {
    fn from(error: DbError) -> Self {
        Self::Store(error.into())
    }
}

impl From<ChunkError> for AuditLogStoreError {
    fn from(error: ChunkError) -> Self {
        match error {
            ChunkError::Taken(_) => Self::IdempotencyConflict,
            ChunkError::Store(error) => error,
        }
    }
}

/// How a chunk's rows are dated: each with its record's own time (a replay), or all with one
/// reading of the store's clock taken right before the chunk's insert (an atomic batch).
#[derive(Clone, Copy)]
pub(super) enum Dating<'c> {
    Recorded,
    // `Clock`, not `TxnClock`: the reading precedes the multi-row insert, which hands out no
    // witness to read after (see `store_chunk`).
    Clock(&'c Clock),
}

/// Validates `records`, then inserts and checks them in one transaction on `db`, in statements of
/// at most `rows` rows: all of them or none. `limits` runs first in the transaction. The writer
/// stores each of its batches this way.
pub(crate) async fn create_rows(
    db: &DatabaseConnection,
    limits: Option<&'static str>,
    rows: NonZeroUsize,
    records: &[AuditRecord],
) -> Result<AuditLogBatchOutcome> {
    let mut taken = HashSet::new();
    loop {
        let batch = StoredBatch::of_records(records, &taken)?;
        let outcome = batch.outcome();
        if batch.entries.is_empty() {
            return Ok(outcome);
        }
        let stored = aster_forge_db::transaction::with_transaction(db, async move |txn| {
            if let Some(limits) = limits {
                txn.execute_sql(limits).await.map_err(DbError::from)?;
            }
            store_chunks(txn, batch.into_chunks(rows), Dating::Recorded).await
        })
        .await;
        match stored {
            Ok(inserted) => {
                log_stored(outcome, inserted);
                return Ok(outcome);
            }
            Err(ChunkError::Taken(claims)) => taken.extend(claims),
            Err(ChunkError::Store(error)) => return Err(error),
        }
    }
}

/// An atomic batch in the product's transaction: the chunks run directly in it, since a lent
/// transaction can't begin a savepoint.
pub(super) async fn create_rows_in(
    txn: &impl InTransaction,
    rows: NonZeroUsize,
    requests: Vec<AuditLogCreate>,
    // Unlocked reading before the insert (`Dating::Clock`), so `Clock`, not `TxnClock`.
    clock: &Clock,
) -> Result<AuditLogBatchOutcome> {
    let batch = StoredBatch::of_requests(requests)?;
    let outcome = batch.outcome();
    let inserted = store_chunks(txn, batch.into_chunks(rows), Dating::Clock(clock)).await?;
    log_stored(outcome, inserted);
    Ok(outcome)
}

/// Stores every chunk on `txn`. Returns how many rows the inserts wrote, where the backend tells
/// ([`store_chunk`]).
async fn store_chunks(
    txn: &impl InTransaction,
    chunks: Vec<Vec<StoredAuditLog>>,
    dating: Dating<'_>,
) -> std::result::Result<Option<u64>, ChunkError> {
    let mut inserted = Some(0_u64);
    for chunk in chunks {
        let written = store_chunk(txn, chunk, dating).await?;
        inserted = sum(inserted, written);
    }
    Ok(inserted)
}

/// Both counts, where the backend tells both.
fn sum(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    left.zip(right)
        .map(|(left, right)| left.saturating_add(right))
}

/// A stored batch, at DEBUG: its distinct entries and how many of them an earlier attempt had
/// already stored, where the backend tells (`MySQL` does not). Never a record value or a key.
fn log_stored(outcome: AuditLogBatchOutcome, inserted: Option<u64>) {
    let already_present = inserted.map(|inserted| outcome.entries.saturating_sub(inserted));
    aster_forge_logging::debug!(
        entries = outcome.entries,
        already_present,
        key_conflicts = outcome.key_conflicts,
        "audit log batch stored"
    );
}

/// Validates `records`, then stores them chunk by chunk, each chunk in its own transaction on
/// `db`, so a failure keeps every chunk committed before it.
pub(super) async fn create_rows_in_chunks(
    db: &DatabaseConnection,
    rows: NonZeroUsize,
    records: Vec<AuditRecord>,
) -> std::result::Result<AuditLogBatchOutcome, AuditLogBatchError> {
    let mut taken = HashSet::new();
    let mut inserted = Some(0_u64);
    // Entries stored so far. `taken` changes their keys, never their order.
    let mut confirmed = 0_usize;
    loop {
        let batch = match StoredBatch::of_records(&records, &taken) {
            Ok(batch) => batch,
            Err(error) => {
                return Err(AuditLogBatchError {
                    error,
                    unconfirmed: records,
                });
            }
        };
        let outcome = batch.outcome();
        let entry_of = batch.entry_of.clone();
        let chunks = batch.into_chunks(rows).into_iter();
        let mut result = Ok(());
        // Every chunk before the last is full.
        for chunk in chunks.skip(confirmed / rows) {
            let entries = chunk.len();
            let stored = aster_forge_db::transaction::with_transaction(db, async move |txn| {
                store_chunk(txn, chunk, Dating::Recorded).await
            })
            .await;
            match stored {
                Ok(written) => inserted = sum(inserted, written),
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
            confirmed = confirmed.saturating_add(entries);
        }
        match result {
            Ok(()) => {
                log_stored(outcome, inserted);
                return Ok(outcome);
            }
            Err(ChunkError::Taken(claims)) => taken.extend(claims),
            Err(ChunkError::Store(error)) => {
                let unconfirmed = records
                    .into_iter()
                    .zip(entry_of)
                    .filter(|(_, entry)| *entry >= confirmed)
                    .map(|(record, _)| record)
                    .collect();
                return Err(AuditLogBatchError { error, unconfirmed });
            }
        }
    }
}

/// One multi-row `INSERT ... ON CONFLICT DO NOTHING`, then, unless the insert wrote every entry,
/// one locking read of the digest stored under every key of the chunk, each compared with its
/// request's. Returns how many rows the insert wrote, or `None` on `MySQL`, whose count includes
/// skipped duplicates, so it always reads.
async fn store_chunk(
    txn: &impl InTransaction,
    chunk: Vec<StoredAuditLog>,
    dating: Dating<'_>,
) -> std::result::Result<Option<u64>, ChunkError> {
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
    // there. Overlapping batches can deadlock on both `MySQL` (duplicate-key locks) and
    // `PostgreSQL` (`ON CONFLICT DO NOTHING` waits on an uncommitted conflicting insert); the
    // error is classified as retryable and a retry is safe.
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
    // As many rows as keys means no key was taken: every key holds the row this transaction just
    // wrote.
    if inserted.is_some_and(|rows| u64::try_from(digests.len()) == Ok(rows)) {
        return Ok(inserted);
    }
    // A locking read, as in `already_present`: the committed rows, kept from changing.
    let stored: Vec<(String, Vec<u8>)> = Entity::find()
        .filter(Column::IdempotencyKey.is_in(digests.keys().map(String::as_str)))
        .all_for_share(txn)
        .await
        .map_err(database)?
        .into_iter()
        .map(|row| {
            let row = row.into_row();
            (
                row.idempotency_key.0.as_str().to_owned(),
                row.request_digest,
            )
        })
        .collect();
    let mut found = 0_usize;
    let mut taken = Vec::new();
    for (key, digest) in stored {
        // The key column is unique, so each key comes back at most once.
        let Some(expected) = digests.get(&key) else {
            continue;
        };
        if digest.as_slice() != expected.as_slice() {
            taken.push((key, *expected));
        }
        found = found.saturating_add(1);
    }
    if !taken.is_empty() {
        return Err(ChunkError::Taken(taken));
    }
    if found != digests.len() {
        return Err(key_disappeared().into());
    }
    Ok(inserted)
}
