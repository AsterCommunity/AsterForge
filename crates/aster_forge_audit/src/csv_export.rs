//! Streaming, formula-safe CSV export of the audit log (#143).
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
//! # Streaming
//!
//! [`AuditCsvExport::next_chunk`] returns the header (after the byte order mark the layout
//! chose), then one chunk per page of at most [`AUDIT_CSV_BATCH_SIZE`] rows, then `None`. The
//! export holds one page at a time and only the last row between pages, so its memory does not
//! grow with the number of rows exported. It is a plain async pull, with no stream or HTTP type;
//! a product adapts it to its response body, for example with `futures::stream::try_unfold`.
//!
//! # Redaction
//!
//! The Forge-owned columns are exported as stored, apart from formula neutralization: they hold
//! the metadata the product recorded, and an export of an audit log is meant to show it. The
//! idempotency key and the request digest are never exported. The details payload is not a
//! Forge column at all: its schema, and which of its keys are secret, belong to the product, so
//! a product that exports details supplies that column and redacts it there.

use std::borrow::Cow;
use std::future::Future;

use aster_forge_utils::csv::{ByteOrderMark, CsvCell, write_record};
use chrono::SecondsFormat;

use crate::store::ExportScan;
use crate::{AuditLogEntry, AuditLogFilter, AuditLogOrder, AuditLogStore, AuditLogStoreError};

#[cfg(test)]
mod tests;

/// Rows per page, and so per chunk, of an export.
pub const AUDIT_CSV_BATCH_SIZE: u64 = 500;

/// A Forge-owned column of the audit log, and the format of its value.
///
/// The format is a stable contract; the header label is the product's choice
/// ([`AuditCsvLayout`]). Every value is written through [`aster_forge_utils::csv`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditLogColumn {
    /// The row id, an integer.
    Id,
    /// The creation time: RFC 3339 in UTC with milliseconds, `2026-08-20T12:00:00.000Z`.
    CreatedAt,
    /// The actor user id, an integer; system events use `0`.
    UserId,
    /// The action wire value.
    Action,
    /// The entity type wire value.
    EntityType,
    /// The entity id, an integer, empty when the entry has none.
    EntityId,
    /// The entity display name, empty when the entry has none.
    EntityName,
    /// The client IP, empty when the entry has none.
    IpAddress,
    /// The user-agent, empty when the entry has none.
    UserAgent,
    /// The free-text fields not stored as requested, with their original sizes
    /// ([`AuditLogTruncation`](crate::AuditLogTruncation)): a JSON object such as
    /// `{"user_agent":2048}`, empty when there are none.
    Truncated,
}

impl AuditLogColumn {
    fn cell(self, entry: &AuditLogEntry) -> CsvCell<'_> {
        match self {
            Self::Id => CsvCell::Integer(entry.id),
            Self::CreatedAt => CsvCell::Text(Cow::Owned(
                entry
                    .created_at
                    .to_rfc3339_opts(SecondsFormat::Millis, true),
            )),
            Self::UserId => CsvCell::Integer(entry.user_id),
            Self::Action => CsvCell::from(entry.action.as_str()),
            Self::EntityType => CsvCell::from(entry.entity_type.as_str()),
            Self::EntityId => CsvCell::from(entry.entity_id),
            Self::EntityName => CsvCell::from(entry.entity_name.as_deref()),
            Self::IpAddress => CsvCell::from(entry.ip_address.as_deref()),
            Self::UserAgent => CsvCell::from(entry.user_agent.as_deref()),
            Self::Truncated => entry
                .truncated
                .to_json()
                .map_or(CsvCell::Empty, CsvCell::from),
        }
    }
}

/// One column of an export: Forge-owned, or the product's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditCsvColumn<C> {
    /// A Forge-owned column.
    Forge(AuditLogColumn),
    /// A product column, written by [`AuditCsvProductColumns::cell`].
    Product(C),
}

/// The shape of an export file: whether it starts with a byte order mark, and its columns in
/// order, each with its header label.
///
/// Forge and product columns interleave in any order. Labels are the product's, localized or
/// not, and are written through the same encoder as the values.
#[derive(Debug, Clone)]
pub struct AuditCsvLayout<C> {
    byte_order_mark: ByteOrderMark,
    columns: Vec<(Cow<'static, str>, AuditCsvColumn<C>)>,
}

impl<C> AuditCsvLayout<C> {
    /// A layout without columns yet; the file starts with `byte_order_mark`.
    #[must_use]
    pub const fn new(byte_order_mark: ByteOrderMark) -> Self {
        Self {
            byte_order_mark,
            columns: Vec::new(),
        }
    }

    /// Appends the Forge-owned `column`, headed `label`.
    #[must_use]
    pub fn forge(mut self, label: impl Into<Cow<'static, str>>, column: AuditLogColumn) -> Self {
        self.columns
            .push((label.into(), AuditCsvColumn::Forge(column)));
        self
    }

    /// Appends the product's `column`, headed `label`.
    #[must_use]
    pub fn product(mut self, label: impl Into<Cow<'static, str>>, column: C) -> Self {
        self.columns
            .push((label.into(), AuditCsvColumn::Product(column)));
        self
    }
}

/// The product's columns of an export.
///
/// Per page, [`Self::load_batch`] loads what the product columns need for those entries (one
/// lookup per page, such as the user names of every actor on it); then [`Self::cell`] writes
/// each product cell from the entry and that batch. A cell's text is neutralized and quoted by
/// Forge like every other cell.
pub trait AuditCsvProductColumns: Send + Sync {
    /// The product's column identifier, usually a field-less enum.
    type Column: Copy + Send + Sync + 'static;
    /// What [`Self::load_batch`] loads for one page.
    type Batch: Send;
    /// A failure of [`Self::load_batch`]; it ends the export.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Loads what the product columns of `entries`, one page in export order, need.
    fn load_batch(
        &self,
        entries: &[AuditLogEntry],
    ) -> impl Future<Output = Result<Self::Batch, Self::Error>> + Send;

    /// The cell of `column` for `entry`, from the page's `batch`.
    fn cell<'a>(
        &'a self,
        column: Self::Column,
        entry: &'a AuditLogEntry,
        batch: &'a Self::Batch,
    ) -> CsvCell<'a>;
}

/// An export with Forge-owned columns only.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProductColumns;

impl AuditCsvProductColumns for NoProductColumns {
    type Column = std::convert::Infallible;
    type Batch = ();
    type Error = std::convert::Infallible;

    fn load_batch(
        &self,
        _entries: &[AuditLogEntry],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        std::future::ready(Ok(()))
    }

    fn cell<'a>(
        &'a self,
        column: Self::Column,
        _entry: &'a AuditLogEntry,
        (): &'a (),
    ) -> CsvCell<'a> {
        match column {}
    }
}

/// Why an export failed.
///
/// `Display` is fixed text; the cause is the `source()`.
#[derive(Debug, thiserror::Error)]
pub enum AuditCsvExportError<E> {
    /// The layout has no columns. Refused before the database is read.
    #[error("the audit CSV layout has no columns")]
    NoColumns,
    /// Reading the audit log failed.
    #[error("the audit CSV export could not read the audit log")]
    Store(#[from] AuditLogStoreError),
    /// The product's [`AuditCsvProductColumns::load_batch`] failed.
    #[error("the audit CSV export's product columns failed")]
    Product(#[source] E),
}

/// Where an export is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// The header is next.
    Header,
    /// The next page is next.
    Rows,
    /// Every chunk was returned.
    Finished,
    /// A chunk failed; nothing follows.
    Failed,
}

/// One streaming export, from [`AuditLogStore::export_csv`].
///
/// Pull it with [`Self::next_chunk`] until `None`. Dropping it early (a client that disconnects)
/// is safe: it holds no transaction, and is logged at DEBUG. Its `Debug` shows only the progress
/// and the counts: never a row, a filter value or the product.
pub struct AuditCsvExport<P: AuditCsvProductColumns> {
    store: AuditLogStore,
    scan: ExportScan,
    layout: AuditCsvLayout<P::Column>,
    product: P,
    progress: Progress,
    rows_written: u64,
}

impl<P: AuditCsvProductColumns> std::fmt::Debug for AuditCsvExport<P> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuditCsvExport")
            .field("progress", &self.progress)
            .field("total", &self.scan.total())
            .field("rows_written", &self.rows_written)
            .finish_non_exhaustive()
    }
}

impl AuditLogStore {
    /// Prepares a streaming CSV export of the entries matching `filter`, in `order`.
    ///
    /// Reads the snapshot the export is bounded by: the largest matching id and the number of
    /// matching rows ([`AuditCsvExport::total`]), in one read snapshot. The total is a preflight
    /// count: check it against the product's row limit before sending anything, knowing that the
    /// rows written can differ from it by concurrent changes. Every page reads the rows up to that
    /// id, as committed when the page runs, each page in its own query with no transaction held
    /// between pages. A row whose transaction allocated its id before the snapshot but committed
    /// after it is exported (although the total missed it) only when it sorts after the rows
    /// already exported; otherwise it is not. A row deleted during the export (retention) is not
    /// exported. Every other matching row is exported exactly once. Records still in
    /// the [`crate::AuditWriter`]'s queue are not stored yet; flush it first when the export must
    /// include them.
    ///
    /// # Errors
    ///
    /// [`AuditCsvExportError::NoColumns`] for a layout without columns, and
    /// [`AuditCsvExportError::Store`] when the snapshot read fails.
    pub async fn export_csv<P: AuditCsvProductColumns>(
        &self,
        filter: AuditLogFilter<'_>,
        order: AuditLogOrder,
        layout: AuditCsvLayout<P::Column>,
        product: P,
    ) -> Result<AuditCsvExport<P>, AuditCsvExportError<P::Error>> {
        if layout.columns.is_empty() {
            return Err(AuditCsvExportError::NoColumns);
        }
        let scan = self.begin_export_scan(&filter, order).await?;
        Ok(AuditCsvExport {
            store: self.clone(),
            scan,
            layout,
            product,
            progress: Progress::Header,
            rows_written: 0,
        })
    }
}

impl<P: AuditCsvProductColumns> AuditCsvExport<P> {
    /// Matching rows at the snapshot [`AuditLogStore::export_csv`] read.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.scan.total()
    }

    /// Data rows written so far. When the export finishes it differs from [`Self::total`] only
    /// by the concurrent changes [`AuditLogStore::export_csv`] describes.
    #[must_use]
    pub const fn rows_written(&self) -> u64 {
        self.rows_written
    }

    /// The next chunk of the file: the byte order mark (if the layout has one) and the header
    /// first, then one chunk per page of at most [`AUDIT_CSV_BATCH_SIZE`] rows, then `None`. An
    /// export that matched nothing is the header alone.
    ///
    /// # Errors
    ///
    /// [`AuditCsvExportError::Store`] when a page read fails, and
    /// [`AuditCsvExportError::Product`] when the product's batch load fails. The export is over
    /// after an error: later calls return `None`.
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, AuditCsvExportError<P::Error>> {
        match self.progress {
            Progress::Header => Ok(Some(self.header())),
            Progress::Rows => {
                let rows = self.rows().await;
                if rows.is_err() {
                    self.progress = Progress::Failed;
                }
                rows
            }
            Progress::Finished | Progress::Failed => Ok(None),
        }
    }

    fn header(&mut self) -> Vec<u8> {
        let mut out = self.layout.byte_order_mark.as_bytes().to_vec();
        write_record(
            &mut out,
            self.layout
                .columns
                .iter()
                .map(|(label, _)| CsvCell::from(label.as_ref())),
        );
        if self.scan.total() == 0 {
            self.finish();
        } else {
            self.progress = Progress::Rows;
        }
        out
    }

    /// The next page as a chunk. Nothing moves until the chunk is built: a call cancelled while
    /// it reads the page or the product loads its batch leaves the export where it was, and the
    /// next call reads the same page again.
    async fn rows(&mut self) -> Result<Option<Vec<u8>>, AuditCsvExportError<P::Error>> {
        let page = self
            .store
            .next_export_page(&self.scan, AUDIT_CSV_BATCH_SIZE)
            .await?;
        let Some(last) = page.last() else {
            self.finish();
            return Ok(None);
        };
        let batch = self
            .product
            .load_batch(&page)
            .await
            .map_err(AuditCsvExportError::Product)?;
        let mut out = Vec::new();
        for entry in &page {
            write_record(
                &mut out,
                self.layout.columns.iter().map(|(_, column)| match column {
                    AuditCsvColumn::Forge(column) => column.cell(entry),
                    AuditCsvColumn::Product(column) => self.product.cell(*column, entry, &batch),
                }),
            );
        }
        let rows = u64::try_from(page.len()).unwrap_or(u64::MAX);
        self.scan.advance(last);
        self.rows_written = self.rows_written.saturating_add(rows);
        if rows < AUDIT_CSV_BATCH_SIZE {
            // A short page is the last one: no query for an empty page after it.
            self.finish();
        }
        Ok(Some(out))
    }

    fn finish(&mut self) {
        self.progress = Progress::Finished;
        aster_forge_logging::debug!(
            total = self.scan.total(),
            rows_written = self.rows_written,
            "audit CSV export finished"
        );
    }
}

/// A product drops an export early when its client disconnects: logged, with how far it got.
impl<P: AuditCsvProductColumns> Drop for AuditCsvExport<P> {
    fn drop(&mut self) {
        if matches!(self.progress, Progress::Header | Progress::Rows) {
            aster_forge_logging::debug!(
                total = self.scan.total(),
                rows_written = self.rows_written,
                "audit CSV export dropped before it finished"
            );
        }
    }
}
