//! Shared audit runtime integration and the audit log table for Aster services.
//!
//! Product crates own audit actions, detail schemas, authorization rules and operator-facing
//! presentation. Forge owns the runtime lifecycle contract shared by Aster products, in one
//! runtime component, [`AuditComponent`] (feature `store`): start the product's writer, record
//! the server start and shutdown entries the product builds, then drain and join the writer
//! before database handles close. The product names the components the shutdown record waits for
//! (for example `aster_forge_mail::MAIL_OUTBOX_COMPONENT`) explicitly.
//!
//! # Which entry point
//!
//! Audit has two write semantics, each with exactly one entry point (#272):
//!
//! | | Best-effort (the default) | Atomic (the exception) |
//! | --- | --- | --- |
//! | Entry | [`AuditWriter`]: a background queue, with a recovery file and replay for failed writes | [`AuditLogStore::create_in`] / [`AuditLogStore::create_many_in`] with the product's `&impl InTransaction` |
//! | Business transaction | None: the product records after its own commit | The same transaction |
//! | On audit failure | Logged and swallowed; failed writes are retained and replayed. The business is never rolled back | The error propagates and the business rolls back, by design: the operation must not count without its entry |
//! | Use for | Logins, downloads, ordinary operations: almost everything | Changes that must not happen without an entry: role or permission changes, storage policy promotion, forced purge |
//! | Accepted loss | An entry still queued when the process crashes after the business commit | None |
//!
//! "Audit must not roll back the business" is guaranteed by choosing the best-effort entry, not by
//! catching errors inside the business transaction: there is no third mode that writes on the
//! caller's connection and swallows the error. [`AuditLogStore::create_many`] replays the
//! writer's unconfirmed records.
//!
//! # Migrating `record` call sites
//!
//! Before #1011 a product supplied the idempotency key of a best-effort audit event, so retrying
//! `record` with the same key deduplicated (or conflicted on different content).
//! [`AuditWriter::record`] now takes a key-less [`AuditLogDraft`] and mints a fresh key for every
//! accepted event: calling `record` again for one logical event writes a second row. Two call
//! shapes follow from that:
//!
//! - **Deliberately a new event** (logins, downloads, ordinary operations): call `record` once
//!   per event. After [`AuditRecordError::DirectFailed`] or [`AuditRecordError::DirectPending`]
//!   the writer still owns that record and retries it itself - do not call `record` again;
//!   observe [`AuditWriter::unconfirmed`] (or `flush`) to see what the writer kept. A refusal
//!   that did not accept the record (`Full`, `NotRunning`, `Invalid`) wrote nothing and may be
//!   recorded again from a clone of the draft.
//! - **One logical event across product retries** (or an entry that must commit with product
//!   data): keep one stable key for the event, give it to the draft with
//!   [`AuditLogDraft::with_key`], and write it atomically through
//!   [`AuditLogStore::create_in`] or [`AuditLogStore::create_many_in`] in the product's
//!   transaction, or through an idempotent enqueue that replays the same key.
//!
//! Features:
//!
//! - `store`: the `aster_forge_audit_logs` table, owned by this crate (RFC 0001):
//!   [`AuditLogStore`], a `ForgeStore` built from a `ForgeReady`, the buffered
//!   [`AuditWriter`] over it, and the streaming, formula-safe CSV export
//!   ([`AuditLogStore::export_csv`]). Runtime-only consumers enable this alone.
//! - `migrations` (implies `store`): the domain's Forge migration set `migrations()` and the
//!   legacy-table import (`legacy`), for the component that runs the migrations.
//! - `tasks` (implies `store`): the domain's upkeep (`AuditLogStore::upkeep`), a scheduled task
//!   the product registers in its leased group.
//! - `test-support` (implies `store`; `[dev-dependencies]` only): the `testing` module, holding
//!   the retention cleanup (`testing::AuditLogRetention`) and the writer's fault control
//!   (`testing::AuditWriterFaults`, from `AuditWriter::faults`), so product tests can drive
//!   refusals and write failures without touching the table. It also enables
//!   `aster_forge_db/test-support`, so a release-profile build that enables it fails.
//!
//! Neither feature selects a database TLS backend: the product selects it once on
//! `aster_forge_db`.
//!
//! # CSV export
//!
//! Forge owns what two products would otherwise get subtly different: the rows (the filters of
//! [`AuditLogFilter`], a total [`AuditLogOrder`], a snapshot bound and keyset pages, see
//! [`AuditLogStore::export_csv`]), the cell encoding (RFC 4180 quoting and formula neutralization
//! through [`aster_forge_utils::csv`], applied to every text cell, product cells included), the
//! value format of the Forge-owned columns ([`AuditLogColumn`]) and the chunking. Products own
//! the HTTP route, permissions, the row limit, the file name, which columns to export and their
//! labels (i18n included), and every product column ([`AuditCsvProductColumns`]): actor names,
//! the details payload and its redaction.
//!
//! ## Streaming
//!
//! [`AuditCsvExport::next_chunk`] returns the header (after the byte order mark the layout
//! chose), then one chunk per page of at most [`AUDIT_CSV_BATCH_SIZE`] rows, then `None`. The
//! export holds one page at a time and only the last row between pages, so its memory does not
//! grow with the number of rows exported. It is a plain async pull, with no stream or HTTP type;
//! a product adapts it to its response body, for example with `futures::stream::try_unfold`.
//!
//! ## Redaction
//!
//! The Forge-owned columns are exported as stored, apart from formula neutralization: they hold
//! the metadata the product recorded, and an export of an audit log is meant to show it. The
//! idempotency key and the request digest are never exported. The details payload is not a
//! Forge column at all: its schema, and which of its keys are secret, belong to the product, so
//! a product that exports details supplies that column and redacts it there.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

#[cfg(feature = "store")]
mod component;
#[cfg(feature = "store")]
mod csv_export;
#[cfg(feature = "store")]
mod db_writer;
#[cfg(feature = "migrations")]
mod migrations;
#[cfg(feature = "store")]
mod recovery;
#[cfg(feature = "store")]
mod store;
#[cfg(feature = "test-support")]
pub mod testing;
#[cfg(feature = "tasks")]
mod upkeep;

#[cfg(feature = "store")]
pub use component::{
    AUDIT_COMPONENT, AUDIT_WRITER_DRAIN_PHASE, AUDIT_WRITER_START_PHASE, AuditComponent,
    AuditWriterPhaseError, DEFAULT_AUDIT_DRAIN_TIMEOUT, LifecycleRecord,
    SERVER_SHUTDOWN_AUDIT_PHASE, SERVER_START_AUDIT_PHASE, ServerLifecycle,
};
#[cfg(feature = "store")]
pub use csv_export::{
    AUDIT_CSV_BATCH_SIZE, AuditCsvColumn, AuditCsvExport, AuditCsvExportError, AuditCsvLayout,
    AuditCsvProductColumns, AuditLogColumn, NoProductColumns,
};
#[cfg(feature = "store")]
pub use db_writer::{
    AuditFinishError, AuditLogBufferConfig, AuditRecordError, AuditWriter, AuditWriterCheckpoint,
    AuditWriterDelta, AuditWriterRefusals, AuditWriterSnapshot, DEFAULT_AUDIT_LOG_BATCH_SIZE,
    DEFAULT_AUDIT_LOG_DELAYED_FLUSH_AFTER, DEFAULT_AUDIT_LOG_QUEUE_CAPACITY, finish_audit,
};
#[cfg(feature = "migrations")]
pub use migrations::{legacy, migrations};
#[cfg(feature = "store")]
pub use recovery::{AuditRecoveryError, preserve_unconfirmed, recovered};
#[cfg(feature = "store")]
pub use store::{
    AuditLogBatchError, AuditLogBatchOutcome, AuditLogCreate, AuditLogCreateOutcome,
    AuditLogCursor, AuditLogDraft, AuditLogEntry, AuditLogField, AuditLogFieldProblem,
    AuditLogFilter, AuditLogOrder, AuditLogQuery, AuditLogQueryError, AuditLogSortKey,
    AuditLogSortValue, AuditLogStore, AuditLogStoreError, AuditLogTruncation, AuditRecord, DOMAIN,
    PAGE_LIMIT_MAX,
};
