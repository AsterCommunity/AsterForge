//! The legacy (pre-`aster_forge_`) `mail_outbox` table and its import into
//! `aster_forge_mail_outbox` (feature `migrations`).
//!
//! **Frozen.** Before Forge owned the table in its own migration set, products created
//! `mail_outbox` in their own migrations with builders Forge exported. This module keeps those
//! builders and names byte for byte (a test pins their SQL on every backend) for two uses:
//!
//! - products' **already shipped** migrations, which keep producing the legacy table they always
//!   produced (only their import path changed, to this module); and
//! - the source shape of [`import`], which moves the rows into `aster_forge_mail_outbox`.
//!
//! Never change anything here, and never use the builders in new migrations.
//!
//! **Adoption.** A product adopts the Forge table with one ordinary product migration appended to
//! its own list (it runs after the Forge migrations, which `run_product_migrations` always runs
//! first): `import().run(manager)` copies pending and sent mail, keeping their ids, and drops the
//! legacy table; on a fresh install the legacy migration creates an empty table and the import
//! drops it. Legacy rows have no idempotency key: the import gives each the key `legacy:<id>` and
//! the request digest of the row as it is at import ([`MailLegacyImport::run`]). See
//! `aster_forge_db_migration::legacy` for the guarantees of the copy and the hard cutover the
//! adoption release needs.
//!
//! TODO(v1.0.0): delete this module, with `aster_forge_db_migration::legacy`, once the products
//! have squashed their migration histories.

use aster_forge_db_migration::ddl::binary_key;
use aster_forge_db_migration::legacy::{LegacyImport, LegacyImportError, LegacyImportOutcome};
use chrono::{DateTime, Utc};
use sea_orm_migration::SchemaManager;
use sea_orm_migration::sea_orm::sea_query::{
    Alias, ColumnDef, Expr, ExprTrait, Index, IndexCreateStatement, Order, Query, Table,
    TableCreateStatement, TableDropStatement,
};
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, TransactionTrait};

use super::names;
use crate::store::digest::{RequestFields, request_digest};

/// Mail outbox table name.
pub const MAIL_OUTBOX_TABLE: &str = "mail_outbox";
/// Stable row id column.
pub const MAIL_OUTBOX_ID_COLUMN: &str = "id";
/// Template code column.
pub const MAIL_OUTBOX_TEMPLATE_CODE_COLUMN: &str = "template_code";
/// Recipient email address column.
pub const MAIL_OUTBOX_TO_ADDRESS_COLUMN: &str = "to_address";
/// Optional recipient display name column.
pub const MAIL_OUTBOX_TO_NAME_COLUMN: &str = "to_name";
/// Stored template payload JSON column.
pub const MAIL_OUTBOX_PAYLOAD_JSON_COLUMN: &str = "payload_json";
/// Dispatch status column.
pub const MAIL_OUTBOX_STATUS_COLUMN: &str = "status";
/// Delivery attempt count column.
pub const MAIL_OUTBOX_ATTEMPT_COUNT_COLUMN: &str = "attempt_count";
/// Next delivery attempt timestamp column.
pub const MAIL_OUTBOX_NEXT_ATTEMPT_AT_COLUMN: &str = "next_attempt_at";
/// Processing claim timestamp column.
pub const MAIL_OUTBOX_PROCESSING_STARTED_AT_COLUMN: &str = "processing_started_at";
/// Sent timestamp column.
pub const MAIL_OUTBOX_SENT_AT_COLUMN: &str = "sent_at";
/// Last delivery error column.
pub const MAIL_OUTBOX_LAST_ERROR_COLUMN: &str = "last_error";
/// Row creation timestamp column.
pub const MAIL_OUTBOX_CREATED_AT_COLUMN: &str = "created_at";
/// Row update timestamp column.
pub const MAIL_OUTBOX_UPDATED_AT_COLUMN: &str = "updated_at";
/// Index name for due-row dispatch scans.
pub const MAIL_OUTBOX_DUE_INDEX: &str = "idx_mail_outbox_due";
/// Index name for stale-processing recovery scans.
pub const MAIL_OUTBOX_PROCESSING_INDEX: &str = "idx_mail_outbox_processing";
/// Index name for sent-row retention scans.
pub const MAIL_OUTBOX_SENT_AT_INDEX: &str = "idx_mail_outbox_sent_at";

const MAIL_TEMPLATE_CODE_MAX_LEN: u32 = 64;

/// Builds the shared `mail_outbox` table creation statement.
#[must_use]
pub fn create_mail_outbox_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(mail_outbox_table())
        .if_not_exists()
        .col(
            ColumnDef::new(mail_outbox_id())
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(mail_outbox_template_code())
                .string_len(MAIL_TEMPLATE_CODE_MAX_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(mail_outbox_to_address())
                .string_len(255)
                .not_null(),
        )
        .col(ColumnDef::new(mail_outbox_to_name()).string_len(255).null())
        .col(ColumnDef::new(mail_outbox_payload_json()).text().not_null())
        .col(
            ColumnDef::new(mail_outbox_status())
                .string_len(16)
                .not_null(),
        )
        .col(
            ColumnDef::new(mail_outbox_attempt_count())
                .integer()
                .not_null()
                .default(0),
        )
        .col(utc_datetime_column(backend, mail_outbox_next_attempt_at()).not_null())
        .col(utc_datetime_column(backend, mail_outbox_processing_started_at()).null())
        .col(utc_datetime_column(backend, mail_outbox_sent_at()).null())
        .col(ColumnDef::new(mail_outbox_last_error()).text().null())
        .col(utc_datetime_column(backend, mail_outbox_created_at()).not_null())
        .col(utc_datetime_column(backend, mail_outbox_updated_at()).not_null())
        .to_owned()
}

/// Builds the shared `mail_outbox` table drop statement.
#[must_use]
pub fn drop_mail_outbox_table() -> TableDropStatement {
    Table::drop()
        .table(mail_outbox_table())
        .if_exists()
        .to_owned()
}

/// Builds the due-row index used by dispatch polling.
#[must_use]
pub fn create_mail_outbox_due_index() -> IndexCreateStatement {
    Index::create()
        .name(MAIL_OUTBOX_DUE_INDEX)
        .table(mail_outbox_table())
        .col(mail_outbox_status())
        .col(mail_outbox_next_attempt_at())
        .col(mail_outbox_created_at())
        .if_not_exists()
        .to_owned()
}

/// Builds the processing-stale index used by dispatch recovery.
#[must_use]
pub fn create_mail_outbox_processing_index() -> IndexCreateStatement {
    Index::create()
        .name(MAIL_OUTBOX_PROCESSING_INDEX)
        .table(mail_outbox_table())
        .col(mail_outbox_status())
        .col(mail_outbox_processing_started_at())
        .col(mail_outbox_created_at())
        .if_not_exists()
        .to_owned()
}

/// Builds the sent timestamp index used by retention and admin queries.
#[must_use]
pub fn create_mail_outbox_sent_at_index() -> IndexCreateStatement {
    Index::create()
        .name(MAIL_OUTBOX_SENT_AT_INDEX)
        .table(mail_outbox_table())
        .col(mail_outbox_sent_at())
        .if_not_exists()
        .to_owned()
}

/// `mail_outbox` into `aster_forge_mail_outbox`: pending and sent mail, ids kept (on `PostgreSQL`
/// the id sequence moves past them), each row with the idempotency key `legacy:<id>` and its
/// request digest. Call [`MailLegacyImport::run`] from a product migration;
/// [`MailLegacyImport::from_table`] reads another legacy table name.
#[must_use]
pub fn import() -> MailLegacyImport {
    MailLegacyImport {
        rows: LegacyImport::new(
            MAIL_OUTBOX_TABLE,
            names::TABLE,
            &[
                MAIL_OUTBOX_ID_COLUMN,
                names::IDEMPOTENCY_KEY,
                names::REQUEST_DIGEST,
                MAIL_OUTBOX_TEMPLATE_CODE_COLUMN,
                MAIL_OUTBOX_TO_ADDRESS_COLUMN,
                MAIL_OUTBOX_TO_NAME_COLUMN,
                MAIL_OUTBOX_PAYLOAD_JSON_COLUMN,
                MAIL_OUTBOX_STATUS_COLUMN,
                MAIL_OUTBOX_ATTEMPT_COUNT_COLUMN,
                MAIL_OUTBOX_NEXT_ATTEMPT_AT_COLUMN,
                MAIL_OUTBOX_PROCESSING_STARTED_AT_COLUMN,
                MAIL_OUTBOX_SENT_AT_COLUMN,
                MAIL_OUTBOX_LAST_ERROR_COLUMN,
                MAIL_OUTBOX_CREATED_AT_COLUMN,
                MAIL_OUTBOX_UPDATED_AT_COLUMN,
            ],
            &[MAIL_OUTBOX_ID_COLUMN],
        )
        .unique_keys(&[&[names::IDEMPOTENCY_KEY]])
        .serial(MAIL_OUTBOX_ID_COLUMN),
    }
}

/// The prefix of the idempotency key an imported legacy row gets: `legacy:<id>`.
pub const LEGACY_IDEMPOTENCY_KEY_PREFIX: &str = "legacy:";

/// Legacy rows whose key and digest one statement batch derives.
const DERIVE_BATCH_ROWS: u64 = 500;

/// The import of the legacy `mail_outbox` table ([`import`]): the generic row copy of
/// `aster_forge_db_migration::legacy::LegacyImport`, preceded by deriving the two columns legacy
/// rows lack.
#[derive(Clone, Debug)]
pub struct MailLegacyImport {
    rows: LegacyImport,
}

impl MailLegacyImport {
    /// Reads the legacy rows from `table` instead of `mail_outbox`.
    #[must_use]
    pub fn from_table(mut self, table: impl Into<String>) -> Self {
        self.rows = self.rows.from_table(table);
        self
    }

    /// The legacy table read.
    #[must_use]
    pub fn source(&self) -> &str {
        self.rows.source()
    }

    /// The `aster_forge_mail_outbox` table written.
    #[must_use]
    pub const fn target(&self) -> &'static str {
        self.rows.target()
    }

    /// Derives each legacy row's idempotency key and request digest, then copies the rows into
    /// the Forge table and drops the legacy table.
    ///
    /// 1. Adds `idempotency_key` and `request_digest` to the legacy table (nullable, if missing)
    ///    and fills them for every row that has no digest yet, in batches of 500, each batch one
    ///    transaction: the key `legacy:<id>`, and the digest of the row's template code,
    ///    recipient, payload and `next_attempt_at` as stored now. A sent row's payload was
    ///    already cleared, so its digest covers the cleared payload: no product can replay a
    ///    legacy request, the digest only keeps the column's invariant. The digest is computed by
    ///    Forge, since `SQLite` has no SHA-256 function.
    /// 2. Runs the row copy of `LegacyImport::run`: checks (a legacy key colliding with a row a
    ///    product already created with that key is refused as `Conflicts`), the server-side copy
    ///    in one transaction, the drop.
    ///
    /// Idempotent: a rerun fills only rows without a digest, and the copy is idempotent itself.
    /// Unlike the copy's own checks, step 1 changes the legacy table before step 2 may refuse
    /// it; the added columns are nullable, so a legacy product build still writes the table.
    ///
    /// # Errors
    ///
    /// [`LegacyImportError::SameTable`] when the source names the Forge table, the errors of
    /// `LegacyImport::run`, and [`LegacyImportError::Database`] for a failed statement of step 1.
    pub async fn run(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<LegacyImportOutcome, LegacyImportError> {
        if self.source().eq_ignore_ascii_case(self.target()) {
            return Err(LegacyImportError::SameTable {
                table: self.source().to_owned(),
            });
        }
        if !manager.has_table(self.source()).await? {
            return Ok(LegacyImportOutcome::NoLegacyTable);
        }
        self.derive_keys(manager).await?;
        self.rows.run(manager).await
    }

    /// Step 1 of [`Self::run`].
    #[expect(
        clippy::disallowed_methods,
        reason = "a migration reports DbErr; each batch commits as a whole, and an unknown commit \
                  outcome is safe: a rerun derives only the rows still without a digest"
    )]
    async fn derive_keys(&self, manager: &SchemaManager<'_>) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        let source = Alias::new(self.source());
        for (column, definition) in [
            (
                names::IDEMPOTENCY_KEY,
                binary_key(backend, names::IDEMPOTENCY_KEY, 191)
                    .null()
                    .to_owned(),
            ),
            (
                names::REQUEST_DIGEST,
                ColumnDef::new(Alias::new(names::REQUEST_DIGEST))
                    .binary_len(32)
                    .null()
                    .to_owned(),
            ),
        ] {
            if !manager.has_column(self.source(), column).await? {
                manager
                    .alter_table(
                        Table::alter()
                            .table(source.clone())
                            .add_column(definition)
                            .to_owned(),
                    )
                    .await?;
            }
        }
        let db = manager.get_connection();
        loop {
            let rows = db
                .query_all(
                    Query::select()
                        .columns(
                            [
                                MAIL_OUTBOX_ID_COLUMN,
                                MAIL_OUTBOX_TEMPLATE_CODE_COLUMN,
                                MAIL_OUTBOX_TO_ADDRESS_COLUMN,
                                MAIL_OUTBOX_TO_NAME_COLUMN,
                                MAIL_OUTBOX_PAYLOAD_JSON_COLUMN,
                                MAIL_OUTBOX_NEXT_ATTEMPT_AT_COLUMN,
                            ]
                            .map(Alias::new),
                        )
                        .from(source.clone())
                        .and_where(Expr::col(Alias::new(names::REQUEST_DIGEST)).is_null())
                        .order_by(Alias::new(MAIL_OUTBOX_ID_COLUMN), Order::Asc)
                        .limit(DERIVE_BATCH_ROWS),
                )
                .await?;
            if rows.is_empty() {
                return Ok(());
            }
            let transaction = db.begin().await?;
            for row in rows {
                let id: i64 = row.try_get("", MAIL_OUTBOX_ID_COLUMN)?;
                let template_code: String = row.try_get("", MAIL_OUTBOX_TEMPLATE_CODE_COLUMN)?;
                let to_address: String = row.try_get("", MAIL_OUTBOX_TO_ADDRESS_COLUMN)?;
                let to_name: Option<String> = row.try_get("", MAIL_OUTBOX_TO_NAME_COLUMN)?;
                let payload_json: String = row.try_get("", MAIL_OUTBOX_PAYLOAD_JSON_COLUMN)?;
                let next_attempt_at: DateTime<Utc> =
                    row.try_get("", MAIL_OUTBOX_NEXT_ATTEMPT_AT_COLUMN)?;
                let digest = request_digest(&RequestFields {
                    template_code: &template_code,
                    to_address: &to_address,
                    to_name: to_name.as_deref(),
                    payload_json: &payload_json,
                    next_attempt_at,
                });
                transaction
                    .execute(
                        Query::update()
                            .table(source.clone())
                            .value(
                                Alias::new(names::IDEMPOTENCY_KEY),
                                format!("{LEGACY_IDEMPOTENCY_KEY_PREFIX}{id}"),
                            )
                            .value(Alias::new(names::REQUEST_DIGEST), digest.to_vec())
                            .and_where(Expr::col(Alias::new(MAIL_OUTBOX_ID_COLUMN)).eq(id)),
                    )
                    .await?;
            }
            transaction.commit().await?;
        }
    }
}

fn mail_outbox_table() -> Alias {
    Alias::new(MAIL_OUTBOX_TABLE)
}

fn mail_outbox_id() -> Alias {
    Alias::new(MAIL_OUTBOX_ID_COLUMN)
}

fn mail_outbox_template_code() -> Alias {
    Alias::new(MAIL_OUTBOX_TEMPLATE_CODE_COLUMN)
}

fn mail_outbox_to_address() -> Alias {
    Alias::new(MAIL_OUTBOX_TO_ADDRESS_COLUMN)
}

fn mail_outbox_to_name() -> Alias {
    Alias::new(MAIL_OUTBOX_TO_NAME_COLUMN)
}

fn mail_outbox_payload_json() -> Alias {
    Alias::new(MAIL_OUTBOX_PAYLOAD_JSON_COLUMN)
}

fn mail_outbox_status() -> Alias {
    Alias::new(MAIL_OUTBOX_STATUS_COLUMN)
}

fn mail_outbox_attempt_count() -> Alias {
    Alias::new(MAIL_OUTBOX_ATTEMPT_COUNT_COLUMN)
}

fn mail_outbox_next_attempt_at() -> Alias {
    Alias::new(MAIL_OUTBOX_NEXT_ATTEMPT_AT_COLUMN)
}

fn mail_outbox_processing_started_at() -> Alias {
    Alias::new(MAIL_OUTBOX_PROCESSING_STARTED_AT_COLUMN)
}

fn mail_outbox_sent_at() -> Alias {
    Alias::new(MAIL_OUTBOX_SENT_AT_COLUMN)
}

fn mail_outbox_last_error() -> Alias {
    Alias::new(MAIL_OUTBOX_LAST_ERROR_COLUMN)
}

fn mail_outbox_created_at() -> Alias {
    Alias::new(MAIL_OUTBOX_CREATED_AT_COLUMN)
}

fn mail_outbox_updated_at() -> Alias {
    Alias::new(MAIL_OUTBOX_UPDATED_AT_COLUMN)
}

fn utc_datetime_column(backend: DatabaseBackend, column: Alias) -> ColumnDef {
    let mut definition = ColumnDef::new(column);
    match backend {
        DatabaseBackend::MySql => {
            definition.custom(Alias::new("datetime(6)"));
        }
        _ => {
            definition.timestamp_with_time_zone();
        }
    }
    definition
}
