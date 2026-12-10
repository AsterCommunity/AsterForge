//! Every statement on `aster_forge_auth_username_holds`: the claim every
//! [`AccountStore::create`] makes of its username first, the hold a registration leaves on it,
//! and (feature `flows`, [`upkeep`]) their upkeep. A hold names no account and holds no address.
//!
//! Why a claim first: a registration with a taken address must answer like one with a free
//! address, and the free one leaves an account with the name. So the taken one holds the name
//! ([`AccountStore::hold_in`]) for the store's registration window, and registering the name
//! again answers "username taken" in both cases. A concurrent registration of the name must wait
//! for the one that holds it, as it waits for an account insert of the name. On `PostgreSQL` only
//! a conflicting insert waits for a row another transaction is inserting, so every `create`
//! claims the name with an insert into this table before it inserts the account: the claim is
//! the one name-taken check over accounts and holds.
//!
//! Why a free address holds the name too: the two registrations must also free the name at the
//! same moment, or waiting out the window tells them apart. So an account created awaiting
//! activation holds its name until its window ends, as the taken one does, and a name a
//! registration held is freed one way only: when the upkeep deletes its expired hold, in the
//! transaction that also removes the account if it never activated
//! (`AccountFlows::delete_unactivated`). Rows that hold nothing (a claim's placeholder, left by
//! every `create` of an account without a window) are deleted apart: deleting one frees nothing.
//!
//! [`AccountStore::create`]: super::AccountStore::create
//! [`AccountStore::hold_in`]: super::AccountStore::hold_in

use aster_forge_db::clock::Clock;
use aster_forge_db::lock;
use aster_forge_db::schema::TableSpec;
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _, Set};

use super::error::{AccountStoreError, Result};

mod entity;
#[cfg(feature = "flows")]
pub(super) mod upkeep;

use entity::{ActiveModel, Column, Entity};

/// The hold table, for the accounts domain's verified set.
pub(super) fn tables() -> Vec<TableSpec> {
    vec![TableSpec::of::<Entity>()]
}

/// The hold table as the migrated schema has it, for the accounts domain's schema test.
#[cfg(all(test, feature = "migrations"))]
pub(super) fn entity_table() -> aster_forge_db_migration::testing::EntityTable {
    use super::migrations::names;
    aster_forge_db_migration::testing::EntityTable::of::<Entity>()
        .index(names::HELD_UNTIL_INDEX, &[names::HELD_UNTIL])
        .binary_key(names::HOLD_USERNAME)
}

/// What a claim found.
pub(super) enum Claim {
    /// No live hold: the name's row is this transaction's, locked, and the clock was read after
    /// its lock.
    Free(DateTime<Utc>),
    /// A hold has the name: until the upkeep deletes it, even past its expiry.
    Held,
}

/// Claims `username`: ensures its row (an epoch placeholder when there is none) and locks it,
/// waiting for a transaction that claims it too, then reads the clock (the claim's time) and
/// tells whether a hold has it. The placeholder holds nothing; upkeep deletes it. A hold counts
/// until the upkeep deletes it, not until its expiry: the upkeep frees the names of both kinds of
/// registration the same way, in one order (see the module documentation).
pub(super) async fn claim(
    txn: &impl InTransaction,
    clock: &Clock,
    username: &str,
) -> Result<Claim> {
    let placeholder = ActiveModel {
        username: Set(username.to_owned()),
        held_until: Set(DateTime::UNIX_EPOCH),
    };
    let locked = lock::ensure_locked(txn, placeholder, [Column::Username]).await?;
    aster_forge_db::pause_point!("username_holds.claimed");
    let now = clock.now(&locked).map_err(AccountStoreError::Clock)?;
    Ok(if locked.into_row().held_until == DateTime::UNIX_EPOCH {
        Claim::Free(now)
    } else {
        Claim::Held
    })
}

/// Holds `username`, which this transaction claimed, until `until`: a registration with a taken
/// address, or an account created awaiting activation, until the end of its window.
pub(super) async fn hold(
    txn: &impl InTransaction,
    username: &str,
    until: DateTime<Utc>,
) -> Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
    )]
    let held = Entity::update_many()
        .col_expr(Column::HeldUntil, sea_orm::sea_query::Expr::value(until))
        .filter(Column::Username.eq(username))
        .exec(txn)
        .await?
        .rows_affected;
    if held == 1 {
        Ok(())
    } else {
        Err(AccountStoreError::ClaimLost)
    }
}
