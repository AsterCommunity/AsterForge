//! Streaming, formula-safe CSV export of the shared `audit_logs` table.
//!
//! Forge owns the mechanics products must not get subtly different: a snapshot-bounded keyset
//! scan with the shared filters and orderings, a row limit checked before any byte is produced,
//! RFC 4180 quoting, spreadsheet formula neutralization, an optional UTF-8 byte order mark and
//! JSON detail redaction. Products own the HTTP route, permissions, file name, the decision which
//! columns to export, product-specific columns, labels and i18n.
//!
//! # Cell safety
//!
//! Every cell is an [`AuditCsvCell`]. Text cells are always passed through
//! [`neutralize_csv_formula`] when encoded, so a product column cannot forget it; only integer
//! and timestamp cells, which cannot start a formula, bypass it.
//!
//! # Streaming
//!
//! [`AuditCsvExport::next_chunk`] returns the header first and then one encoded chunk per
//! database page. Memory is bounded by one page (`batch_size` rows) regardless of the export
//! size. Products adapt it to their HTTP body stream, for example with
//! `futures::stream::try_unfold`.

use std::borrow::Cow;
use std::fmt::Write as _;

use aster_forge_db::DbError;
use aster_forge_db::audit_log::{
    AuditLogEntry, AuditLogExportSnapshot, AuditLogFilters, AuditLogOrder,
    audit_log_export_snapshot, find_audit_log_export_page, verify_audit_log_schema,
};
use chrono::{DateTime, SecondsFormat, Utc};
use sea_orm::{DatabaseConnection, DatabaseTransaction};

/// Default rows per database page and per encoded chunk.
pub const AUDIT_CSV_DEFAULT_BATCH_SIZE: u64 = 500;
/// Largest accepted page size.
pub const AUDIT_CSV_MAX_BATCH_SIZE: u64 = 10_000;
/// UTF-8 byte order mark, written first when [`AuditCsvExportOptions::byte_order_mark`] is set.
pub const UTF8_BYTE_ORDER_MARK: &[u8] = b"\xEF\xBB\xBF";

/// Leading characters that make spreadsheet applications evaluate a cell as a formula.
///
/// The ASCII set (`=`, `+`, `-`, `@`, tab, carriage return, line feed) follows the OWASP CSV
/// injection guidance. The full-width forms (`＝`, `＋`, `－`, `＠`) are included because some
/// spreadsheet locales normalize them to their ASCII equivalents on input.
pub const CSV_FORMULA_PREFIXES: &[char] = &[
    '=', '+', '-', '@', '\t', '\r', '\n', '\u{FF1D}', '\u{FF0B}', '\u{FF0D}', '\u{FF20}',
];

/// Prefixes a value with `'` when it starts with a [`CSV_FORMULA_PREFIXES`] character, also
/// after leading whitespace (some spreadsheet imports trim it before evaluating).
///
/// The apostrophe makes spreadsheet applications show the value as text; the value is otherwise
/// unchanged, so it stays readable and searchable.
#[must_use]
pub fn neutralize_csv_formula(value: &str) -> Cow<'_, str> {
    if value.starts_with(CSV_FORMULA_PREFIXES)
        || value.trim_start().starts_with(CSV_FORMULA_PREFIXES)
    {
        Cow::Owned(format!("'{value}"))
    } else {
        Cow::Borrowed(value)
    }
}

/// One CSV cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditCsvCell {
    /// An empty cell (for example a `NULL` column).
    Empty,
    /// Text, formula-neutralized and quoted as needed when encoded.
    Text(String),
    /// An integer, written in decimal.
    Integer(i64),
    /// A timestamp, written as RFC 3339 UTC with milliseconds (`2026-08-20T12:00:00.000Z`).
    Timestamp(DateTime<Utc>),
}

impl AuditCsvCell {
    /// A text cell, or [`AuditCsvCell::Empty`] for `None`.
    #[must_use]
    pub fn text(value: Option<impl Into<String>>) -> Self {
        value.map_or(Self::Empty, |value| Self::Text(value.into()))
    }

    /// An integer cell, or [`AuditCsvCell::Empty`] for `None`.
    #[must_use]
    pub fn integer(value: Option<i64>) -> Self {
        value.map_or(Self::Empty, Self::Integer)
    }
}

/// A column of the shared `audit_logs` table with a stable header name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditCsvColumn {
    /// `id`.
    Id,
    /// `created_at`.
    CreatedAt,
    /// `actor_user_id` (the `user_id` column; system events use `0`).
    ActorUserId,
    /// `action`.
    Action,
    /// `entity_type`.
    EntityType,
    /// `entity_id`.
    EntityId,
    /// `entity_name`.
    EntityName,
    /// `detail`: the raw details JSON. Prefer [`AuditCsvBaseRows`] with a redaction predicate.
    Details,
    /// `ip_address`.
    IpAddress,
    /// `user_agent`.
    UserAgent,
    /// `correlation_id`.
    CorrelationId,
}

/// Every base column in the stable default order.
pub const AUDIT_CSV_BASE_COLUMNS: [AuditCsvColumn; 11] = [
    AuditCsvColumn::Id,
    AuditCsvColumn::CreatedAt,
    AuditCsvColumn::ActorUserId,
    AuditCsvColumn::Action,
    AuditCsvColumn::EntityType,
    AuditCsvColumn::EntityId,
    AuditCsvColumn::EntityName,
    AuditCsvColumn::Details,
    AuditCsvColumn::IpAddress,
    AuditCsvColumn::UserAgent,
    AuditCsvColumn::CorrelationId,
];

impl AuditCsvColumn {
    /// Stable header name.
    #[must_use]
    pub const fn header(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::CreatedAt => "created_at",
            Self::ActorUserId => "actor_user_id",
            Self::Action => "action",
            Self::EntityType => "entity_type",
            Self::EntityId => "entity_id",
            Self::EntityName => "entity_name",
            Self::Details => "detail",
            Self::IpAddress => "ip_address",
            Self::UserAgent => "user_agent",
            Self::CorrelationId => "correlation_id",
        }
    }

    /// The cell of this column for `row`.
    #[must_use]
    pub fn cell(self, row: &AuditLogEntry) -> AuditCsvCell {
        match self {
            Self::Id => AuditCsvCell::Integer(row.id),
            Self::CreatedAt => AuditCsvCell::Timestamp(row.created_at),
            Self::ActorUserId => AuditCsvCell::Integer(row.user_id),
            Self::Action => AuditCsvCell::Text(row.action.clone()),
            Self::EntityType => AuditCsvCell::Text(row.entity_type.clone()),
            Self::EntityId => AuditCsvCell::integer(row.entity_id),
            Self::EntityName => AuditCsvCell::text(row.entity_name.clone()),
            Self::Details => AuditCsvCell::text(row.details.clone()),
            Self::IpAddress => AuditCsvCell::text(row.ip_address.clone()),
            Self::UserAgent => AuditCsvCell::text(row.user_agent.clone()),
            Self::CorrelationId => AuditCsvCell::text(row.correlation_id.clone()),
        }
    }
}

/// Removes every object key for which `is_sensitive` returns `true`, recursively.
pub fn redact_json_keys(value: &mut serde_json::Value, is_sensitive: &dyn Fn(&str) -> bool) {
    match value {
        serde_json::Value::Object(object) => {
            object.retain(|key, _| !is_sensitive(key));
            for nested in object.values_mut() {
                redact_json_keys(nested, is_sensitive);
            }
        }
        serde_json::Value::Array(values) => {
            for nested in values {
                redact_json_keys(nested, is_sensitive);
            }
        }
        _ => {}
    }
}

/// Parses a details JSON string and redacts it, or returns `None` for `None` or invalid JSON.
///
/// Invalid JSON is dropped rather than exported raw, because unparsed text could carry a value
/// the redaction would have removed. The warning names the row, never the content.
#[must_use]
pub fn parse_redacted_details(
    raw: Option<&str>,
    audit_log_id: i64,
    is_sensitive: &dyn Fn(&str) -> bool,
) -> Option<serde_json::Value> {
    let raw = raw?;
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(mut details) => {
            redact_json_keys(&mut details, is_sensitive);
            Some(details)
        }
        Err(error) => {
            tracing::warn!(
                audit_log_id,
                %error,
                "omitting invalid audit details from CSV export"
            );
            None
        }
    }
}

/// Appends one encoded record (cells and a `\n` terminator) to `out`.
///
/// Text is formula-neutralized first. Fields containing `,`, `;`, a tab, `"`, CR or LF are
/// quoted with `"` doubled: `;` and tab are the field separators of spreadsheet locales that do
/// not split on `,`, where an unquoted `a;=1` would start a new cell with a formula.
pub fn write_csv_record<'a>(out: &mut Vec<u8>, cells: impl IntoIterator<Item = &'a AuditCsvCell>) {
    let mut first = true;
    for cell in cells {
        if !first {
            out.push(b',');
        }
        first = false;
        match cell {
            AuditCsvCell::Empty => {}
            AuditCsvCell::Integer(value) => {
                let mut text = String::new();
                let _ = write!(text, "{value}");
                out.extend_from_slice(text.as_bytes());
            }
            AuditCsvCell::Timestamp(value) => out.extend_from_slice(
                value
                    .to_rfc3339_opts(SecondsFormat::Millis, true)
                    .as_bytes(),
            ),
            AuditCsvCell::Text(value) => write_text_field(out, &neutralize_csv_formula(value)),
        }
    }
    out.push(b'\n');
}

fn write_text_field(out: &mut Vec<u8>, value: &str) {
    if value.contains([',', ';', '\t', '"', '\r', '\n']) {
        out.push(b'"');
        for byte in value.bytes() {
            if byte == b'"' {
                out.push(b'"');
            }
            out.push(byte);
        }
        out.push(b'"');
    } else {
        out.extend_from_slice(value.as_bytes());
    }
}

/// Maps one page of audit rows to CSV records.
///
/// Implementations may load product context per page (for example user names for the actor ids
/// in the batch) and must return exactly one record per row, each with as many cells as
/// [`Self::headers`].
#[async_trait::async_trait]
pub trait AuditCsvRows: Send {
    /// Product error raised while mapping a page.
    type Error: Send;

    /// Header labels, in column order. Products may localize them.
    fn headers(&self) -> Vec<String>;

    /// Records for one page of rows.
    async fn rows(
        &mut self,
        batch: &[AuditLogEntry],
    ) -> Result<Vec<Vec<AuditCsvCell>>, Self::Error>;
}

/// Exports a fixed list of base columns; details are parsed and redacted by a predicate.
pub struct AuditCsvBaseRows {
    columns: Vec<AuditCsvColumn>,
    is_sensitive: Box<dyn Fn(&str) -> bool + Send + Sync>,
}

impl AuditCsvBaseRows {
    /// Exports `columns`; detail object keys for which `is_sensitive` is `true` are removed.
    #[must_use]
    pub fn new(
        columns: impl Into<Vec<AuditCsvColumn>>,
        is_sensitive: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            columns: columns.into(),
            is_sensitive: Box::new(is_sensitive),
        }
    }

    /// The cell of `column` for `row`, with details parsed and redacted.
    #[must_use]
    pub fn cell(&self, column: AuditCsvColumn, row: &AuditLogEntry) -> AuditCsvCell {
        if column == AuditCsvColumn::Details {
            return AuditCsvCell::text(
                parse_redacted_details(row.details.as_deref(), row.id, &*self.is_sensitive)
                    .map(|details| details.to_string()),
            );
        }
        column.cell(row)
    }
}

#[async_trait::async_trait]
impl AuditCsvRows for AuditCsvBaseRows {
    type Error = std::convert::Infallible;

    fn headers(&self) -> Vec<String> {
        self.columns
            .iter()
            .map(|column| column.header().to_string())
            .collect()
    }

    async fn rows(
        &mut self,
        batch: &[AuditLogEntry],
    ) -> Result<Vec<Vec<AuditCsvCell>>, Self::Error> {
        Ok(batch
            .iter()
            .map(|row| {
                self.columns
                    .iter()
                    .map(|column| self.cell(*column, row))
                    .collect()
            })
            .collect())
    }
}

/// Export settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditCsvExportOptions {
    /// Rows per database page and encoded chunk, clamped to `1..=AUDIT_CSV_MAX_BATCH_SIZE`.
    pub batch_size: u64,
    /// Exports matching more rows than this are refused before any byte is produced.
    pub max_rows: Option<u64>,
    /// Whether the first chunk starts with a UTF-8 byte order mark (for spreadsheet imports
    /// that otherwise assume a legacy code page).
    pub byte_order_mark: bool,
}

impl Default for AuditCsvExportOptions {
    fn default() -> Self {
        Self {
            batch_size: AUDIT_CSV_DEFAULT_BATCH_SIZE,
            max_rows: None,
            byte_order_mark: false,
        }
    }
}

/// Failure of an audit CSV export.
#[derive(Debug, thiserror::Error)]
pub enum AuditCsvExportError<E> {
    /// The export matched more rows than [`AuditCsvExportOptions::max_rows`].
    #[error("audit CSV export matched {total} rows; the maximum is {max_rows}")]
    RowLimitExceeded {
        /// Rows matched by the snapshot.
        total: u64,
        /// The configured limit.
        max_rows: u64,
    },
    /// The row mapper returned a record whose cell count differs from the header.
    #[error("audit CSV row mapper returned {actual} cells for {expected} columns")]
    ColumnMismatch {
        /// Header column count.
        expected: usize,
        /// Cells in the offending record.
        actual: usize,
    },
    /// The row mapper returned a different number of records than rows in the page.
    #[error("audit CSV row mapper returned {actual} records for {expected} rows")]
    RowCountMismatch {
        /// Rows in the page.
        expected: usize,
        /// Records returned.
        actual: usize,
    },
    /// A database operation failed (including a missing Forge migration).
    #[error(transparent)]
    Database(#[from] DbError),
    /// The product row mapper failed.
    #[error("audit CSV row mapper failed")]
    Rows(#[source] E),
}

enum ExportState {
    Header,
    Rows,
    Done,
}

/// One streaming export run over a consistent snapshot.
pub struct AuditCsvExport<M> {
    /// The read snapshot every query of this export runs in; released when the export ends.
    reader: Option<DatabaseTransaction>,
    filters: AuditLogFilters,
    order: AuditLogOrder,
    snapshot: Option<AuditLogExportSnapshot>,
    cursor: Option<AuditLogEntry>,
    rows: M,
    headers: Vec<String>,
    options: AuditCsvExportOptions,
    state: ExportState,
    streamed: u64,
}

impl<M> AuditCsvExport<M>
where
    M: AuditCsvRows,
{
    /// Verifies the schema, opens a read snapshot, takes the export snapshot in it and checks the
    /// row limit.
    ///
    /// The count and every page run in that one read snapshot
    /// ([`aster_forge_db::transaction::begin_read_snapshot`]), so a row with a smaller id that
    /// commits after the export started never appears and [`Self::total`] is exact. The snapshot
    /// holds one connection until the export ends; pass the reader handle. Products that buffer
    /// audit writes flush their writer first so the export includes them.
    ///
    /// # Errors
    ///
    /// Returns [`AuditCsvExportError::RowLimitExceeded`] when the snapshot is larger than
    /// `max_rows`, or [`AuditCsvExportError::Database`] when a query fails.
    pub async fn prepare(
        db: DatabaseConnection,
        filters: AuditLogFilters,
        order: AuditLogOrder,
        rows: M,
        options: AuditCsvExportOptions,
    ) -> Result<Self, AuditCsvExportError<M::Error>> {
        verify_audit_log_schema(&db).await?;
        let reader = aster_forge_db::transaction::begin_read_snapshot(&db).await?;
        let snapshot = match audit_log_export_snapshot(&reader, &filters).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                release(reader).await;
                return Err(error.into());
            }
        };
        let total = snapshot.map_or(0, |snapshot| snapshot.total);
        if let Some(max_rows) = options.max_rows
            && total > max_rows
        {
            release(reader).await;
            return Err(AuditCsvExportError::RowLimitExceeded { total, max_rows });
        }
        let headers = rows.headers();
        Ok(Self {
            reader: Some(reader),
            filters,
            order,
            snapshot,
            cursor: None,
            rows,
            headers,
            options: AuditCsvExportOptions {
                batch_size: options.batch_size.clamp(1, AUDIT_CSV_MAX_BATCH_SIZE),
                ..options
            },
            state: ExportState::Header,
            streamed: 0,
        })
    }

    /// Rows in the snapshot; the export streams exactly these rows.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.snapshot.map_or(0, |snapshot| snapshot.total)
    }

    /// Rows encoded so far.
    #[must_use]
    pub const fn streamed(&self) -> u64 {
        self.streamed
    }

    /// Returns the next encoded chunk: the header first, then one chunk per page; `None` at
    /// the end. An empty export yields only the header.
    ///
    /// # Errors
    ///
    /// Returns a database, mapper or contract error. The export must not be continued after an
    /// error.
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, AuditCsvExportError<M::Error>> {
        match self.state {
            ExportState::Header => {
                let mut out = Vec::new();
                if self.options.byte_order_mark {
                    out.extend_from_slice(UTF8_BYTE_ORDER_MARK);
                }
                let header: Vec<AuditCsvCell> = self
                    .headers
                    .iter()
                    .map(|label| AuditCsvCell::Text(label.clone()))
                    .collect();
                write_csv_record(&mut out, &header);
                if self.snapshot.is_some() {
                    self.state = ExportState::Rows;
                } else {
                    self.finish().await;
                }
                Ok(Some(out))
            }
            ExportState::Rows => self.next_rows().await,
            ExportState::Done => Ok(None),
        }
    }

    /// Ends the export and releases its read snapshot.
    async fn finish(&mut self) {
        self.state = ExportState::Done;
        if let Some(reader) = self.reader.take() {
            release(reader).await;
        }
    }

    async fn next_rows(&mut self) -> Result<Option<Vec<u8>>, AuditCsvExportError<M::Error>> {
        let (Some(snapshot), Some(reader)) = (self.snapshot, self.reader.as_ref()) else {
            self.finish().await;
            return Ok(None);
        };
        let page = find_audit_log_export_page(
            reader,
            &self.filters,
            self.order,
            snapshot,
            self.cursor.as_ref(),
            self.options.batch_size,
        )
        .await?;
        if page.is_empty() {
            self.finish().await;
            return Ok(None);
        }
        let records = self
            .rows
            .rows(&page)
            .await
            .map_err(AuditCsvExportError::Rows)?;
        if records.len() != page.len() {
            return Err(AuditCsvExportError::RowCountMismatch {
                expected: page.len(),
                actual: records.len(),
            });
        }
        let mut out = Vec::new();
        for record in &records {
            if record.len() != self.headers.len() {
                return Err(AuditCsvExportError::ColumnMismatch {
                    expected: self.headers.len(),
                    actual: record.len(),
                });
            }
            write_csv_record(&mut out, record);
        }
        let page_len = u64::try_from(page.len()).unwrap_or(u64::MAX);
        self.streamed = self.streamed.saturating_add(page_len);
        self.cursor = page.into_iter().last();
        if page_len < self.options.batch_size {
            self.finish().await;
        }
        Ok(Some(out))
    }
}

/// Ends a read snapshot. It only read, so a failure to roll it back loses nothing; it is logged.
async fn release(reader: DatabaseTransaction) {
    if let Err(error) = aster_forge_db::transaction::rollback(reader).await {
        tracing::warn!(%error, "failed to release the audit CSV export read snapshot");
    }
}

// The tests connect to SQLite, which needs the database runtime a `db-writer` feature selects.
#[cfg(all(test, any(feature = "db-writer", feature = "db-writer-native-tls")))]
mod tests;
