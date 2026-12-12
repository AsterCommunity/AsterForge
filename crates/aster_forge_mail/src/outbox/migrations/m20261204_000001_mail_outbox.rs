//! Frozen: creates `aster_forge_mail_outbox` and its indexes. A later change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, large_text, short_text, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

pub(super) const NAME: &str = "m20261204_000001_mail_outbox";

pub(super) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::TABLE),
    create,
    &[
        ForgeIndex::new(names::IDEMPOTENCY_KEY_INDEX, &[names::IDEMPOTENCY_KEY]).unique(),
        ForgeIndex::new(
            names::DUE_INDEX,
            &[names::STATUS, names::NEXT_ATTEMPT_AT, names::CREATED_AT],
        ),
        ForgeIndex::new(
            names::PROCESSING_INDEX,
            &[names::STATUS, names::CLAIM_STALE_AT, names::CREATED_AT],
        ),
        ForgeIndex::new(names::SENT_AT_INDEX, &[names::SENT_AT]),
        ForgeIndex::new(
            names::SUPERSEDE_INDEX,
            &[names::SUPERSEDE_KEY, names::STATUS],
        ),
    ],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new(names::ID))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        // A retry with the same key finds the row instead of creating a second one (#232).
        .col(binary_key(backend, names::IDEMPOTENCY_KEY, 191).not_null())
        .col(
            ColumnDef::new(Alias::new(names::REQUEST_DIGEST))
                .binary_len(32)
                .not_null(),
        )
        .col(binary_key(backend, names::TEMPLATE_CODE, 64).not_null())
        .col(short_text(names::TO_ADDRESS, 255).not_null())
        .col(short_text(names::TO_NAME, 255).null())
        // A rendered template's variables, up to `MAIL_OUTBOX_PAYLOAD_MAX_BYTES` (the store refuses
        // more before any statement): `mediumtext` on `MySQL`, whose `text` holds 65,535 bytes.
        .col(large_text(backend, names::PAYLOAD_JSON).not_null())
        .col(binary_key(backend, names::STATUS, 16).not_null())
        .col(
            ColumnDef::new(Alias::new(names::ATTEMPT_COUNT))
                .integer()
                .not_null()
                .default(0),
        )
        .col(timestamp(backend, names::NEXT_ATTEMPT_AT).not_null())
        .col(timestamp(backend, names::PROCESSING_STARTED_AT).null())
        // Each claim's own deadline, from the claimant's takeover window (#239).
        .col(timestamp(backend, names::CLAIM_STALE_AT).null())
        .col(timestamp(backend, names::SENT_AT).null())
        .col(last_error_column())
        .col(timestamp(backend, names::CREATED_AT).not_null())
        .col(timestamp(backend, names::UPDATED_AT).not_null())
        .col(
            ColumnDef::new(Alias::new(names::STATE_VERSION))
                .big_integer()
                .not_null()
                .default(0),
        )
        // `aster_forge_utils::id::RuntimeId::BYTES`; operators only, never a fence (#239).
        .col(binary_key(backend, names::CLAIMED_BY, 40).null())
        // SHA-256 of the purpose and the normalized recipient, for a mail that supersedes the
        // unsent ones before it (#149); `NULL` for one that supersedes nothing.
        .col(
            ColumnDef::new(Alias::new(names::SUPERSEDE_KEY))
                .binary_len(32)
                .null(),
        )
        .to_owned()
}

/// The `last_error` column: `text`. What fills it is always one of the outbox's own short, fixed
/// messages (a `MailDeliveryError`'s `Display`, or the dispatcher's claim-release note), never
/// server or product text, so it stays far inside `text` on every backend.
#[expect(
    clippy::disallowed_methods,
    reason = "last_error stays `text`: it only ever holds the outbox's own short fixed messages (MailDeliveryError's Display, the claim-release note), never server or product text (#713)"
)]
fn last_error_column() -> ColumnDef {
    ColumnDef::new(Alias::new(names::LAST_ERROR))
        .text()
        .null()
        .to_owned()
}
