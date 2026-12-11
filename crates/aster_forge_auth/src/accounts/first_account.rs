//! `aster_forge_auth_first_account`: one row, written in the transaction that creates the first
//! account (`AccountStore::create_row`) or imports the first accounts, and never deleted or updated.
//! [`AccountStore::any_ever_in`](super::AccountStore::any_ever_in) reads it, so "an account
//! existed here" does not depend on the account rows: the removal of accounts that never
//! activated deletes rows for good, and must not reopen a product's first-run setup by deleting
//! the last one.

use aster_forge_db::schema::TableSpec;
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::OnConflict;
use sea_orm::{ConnectionTrait, DbErr, EntityTrait as _, QuerySelect as _, Set};

mod entity;

use entity::{ActiveModel, Column, Entity};

/// The key of the one row.
const ROW: i32 = 1;

/// The table, for the accounts domain's verified set.
pub(super) fn tables() -> Vec<TableSpec> {
    vec![TableSpec::of::<Entity>()]
}

/// The table as the migrated schema has it, for the accounts domain's schema test.
#[cfg(all(test, feature = "migrations"))]
pub(super) fn entity_table() -> aster_forge_db_migration::testing::EntityTable {
    aster_forge_db_migration::testing::EntityTable::of::<Entity>()
}

/// Whether the row exists: an account was created or imported here once.
pub(super) async fn recorded(conn: &impl ConnectionTrait) -> Result<bool, DbErr> {
    Ok(Entity::find()
        .select_only()
        .column(Column::Id)
        .into_tuple::<i32>()
        .one(conn)
        .await?
        .is_some())
}

/// Writes the row in `txn`, which creates or imports accounts, unless it exists: `at` is when the
/// first account was created. A plain read first, so only the first account's transaction
/// writes; two first accounts at once both insert, the later one waits for the earlier one's
/// commit and then leaves the row as it is (`ON CONFLICT DO NOTHING`; on `MySQL`
/// `ON DUPLICATE KEY UPDATE id = id`, which changes nothing).
pub(super) async fn record(txn: &impl InTransaction, at: DateTime<Utc>) -> Result<(), DbErr> {
    if recorded(txn).await? {
        return Ok(());
    }
    Entity::insert(ActiveModel {
        id: Set(ROW),
        created_at: Set(at),
    })
    .on_conflict(
        OnConflict::column(Column::Id)
            .do_nothing_on([Column::Id])
            .to_owned(),
    )
    .exec_without_returning(txn)
    .await?;
    Ok(())
}
