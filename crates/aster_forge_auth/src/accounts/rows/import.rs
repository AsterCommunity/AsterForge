//! The import's writes: the account table emptied and filled again from the judged legacy rows.

use std::num::NonZeroUsize;

use aster_forge_db::bind_limit::items_per_statement;
use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, EntityTrait as _, QueryTrait as _, Set};

use super::entity::{ActiveModel, Entity};
use crate::accounts::import::ImportedAccount;
use crate::accounts::model::EmailStanding;

/// The columns one row binds.
const COLUMNS_PER_ROW: NonZeroUsize = NonZeroUsize::MIN.saturating_add(13);

/// Deletes every account row: the legacy table is the truth until it is moved, so each run copies
/// all of it again. A row another table references refuses the delete (`RESTRICT`).
pub(in crate::accounts) async fn empty(conn: &impl ConnectionTrait) -> Result<u64, DbErr> {
    Ok(Entity::delete_many().exec(conn).await?.rows_affected)
}

/// Inserts `accounts` with their ids, in as many statements as the bind limit needs. On `MySQL`
/// an id of `0` is kept, not renumbered (`NO_AUTO_VALUE_ON_ZERO` for these statements only).
pub(in crate::accounts) async fn insert_all(
    conn: &impl ConnectionTrait,
    accounts: &[ImportedAccount],
) -> Result<(), DbErr> {
    let backend = conn.get_database_backend();
    let hint = if backend == DatabaseBackend::MySql {
        aster_forge_db_migration::legacy::keep_zero_ids_hint(conn).await?
    } else {
        String::new()
    };
    let per_statement = items_per_statement(backend, COLUMNS_PER_ROW).get();
    for chunk in accounts.chunks(per_statement) {
        let mut statement = Entity::insert_many(chunk.iter().map(row)).build(backend);
        statement.sql = statement
            .sql
            .replacen("INSERT ", &format!("INSERT {hint}"), 1);
        conn.execute_raw(statement).await?;
    }
    Ok(())
}

/// The row of one imported account.
fn row(account: &ImportedAccount) -> ActiveModel {
    ActiveModel {
        id: Set(account.id.get()),
        public_id: Set(account.public_id.to_string()),
        username: Set(account.username.clone()),
        email: Set(Some(account.email.clone())),
        email_standing: Set(Some(account.standing.as_str().to_owned())),
        email_proven_at: Set(match account.standing {
            EmailStanding::Proven { at } => Some(at),
            _ => None,
        }),
        pending_email: Set(None),
        password_hash: Set(account.password_hash.clone()),
        status: Set(account.status.as_str().to_owned()),
        must_change_password: Set(account.must_change_password),
        session_version: Set(account.session_version),
        deleted_at: Set(None),
        created_at: Set(account.created_at),
        updated_at: Set(account.updated_at),
    }
}
