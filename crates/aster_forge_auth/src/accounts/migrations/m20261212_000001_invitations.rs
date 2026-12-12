//! Frozen once released: creates `aster_forge_auth_invitations` (#683) and its indexes. A later
//! change is a new entry.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use aster_forge_db_migration::{CreateForgeTable, ForgeIndex, ForgeTableName};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::names;

/// The entry's persistent name, recorded as `com.astercosm.forge.auth.accounts/<NAME>`.
pub(crate) const NAME: &str = "m20261212_000001_invitations";

pub(crate) const ENTRY: CreateForgeTable = CreateForgeTable::new(
    NAME,
    ForgeTableName::new(names::INVITATIONS_TABLE),
    create,
    &[
        ForgeIndex::new(
            names::INVITATIONS_EMAIL_INDEX,
            &[names::INVITATION_EMAIL, names::INVITATION_STATUS],
        ),
        ForgeIndex::new(
            names::INVITATIONS_ISSUED_INDEX,
            &[names::INVITATION_ISSUED_AT, names::INVITATION_ID],
        ),
    ],
);

fn create(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(names::INVITATIONS_TABLE))
        .if_not_exists()
        .col(
            ColumnDef::new(Alias::new(names::INVITATION_ID))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        // Compared byte for byte (an issue finds the address's pending invitations by it).
        .col(binary_key(backend, names::INVITATION_EMAIL, 254).null())
        .col(binary_key(backend, names::INVITATION_STATUS, 16).not_null())
        // Plain ids, no keys into the account table: who issued an invitation and who accepted
        // it are history, as an audit entry's account is.
        .col(
            ColumnDef::new(Alias::new(names::INVITATION_ISSUED_BY))
                .big_integer()
                .null(),
        )
        .col(
            ColumnDef::new(Alias::new(names::INVITATION_ACCEPTED_ACCOUNT_ID))
                .big_integer()
                .null(),
        )
        .col(timestamp(backend, names::INVITATION_ISSUED_AT).not_null())
        .col(timestamp(backend, names::INVITATION_EXPIRES_AT).not_null())
        .col(timestamp(backend, names::INVITATION_ENDED_AT).null())
        .to_owned()
}
