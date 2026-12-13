//! The import's writes: the account table emptied and filled again from the judged legacy rows.

use std::num::NonZeroUsize;

use aster_forge_db::bind_limit::items_per_statement;
use aster_forge_db_migration::legacy::insert_keeping_ids;
use sea_orm::{ConnectionTrait, DbErr, EntityTrait as _, Iterable as _, QueryTrait as _, Set};

use super::entity::{ActiveModel, Column, Entity};
use crate::accounts::import::ImportedAccount;
use crate::accounts::model::EmailStanding;

/// Deletes every account row: the legacy table is the truth until it is moved, so each run copies
/// all of it again. A row another table references refuses the delete (`RESTRICT`).
pub(in crate::accounts) async fn empty(conn: &impl ConnectionTrait) -> Result<u64, DbErr> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the account import's reset empties the whole table at migration time, with one writer (#543 Q6)"
    )]
    let deleted = Entity::delete_many().exec(conn).await?.rows_affected;
    Ok(deleted)
}

/// Inserts `accounts` with their ids, in as many statements as the bind limit needs. On `MySQL`
/// an id of `0` is kept, not renumbered (`NO_AUTO_VALUE_ON_ZERO` for these statements only).
pub(in crate::accounts) async fn insert_all(
    conn: &impl ConnectionTrait,
    accounts: &[ImportedAccount],
) -> Result<(), DbErr> {
    let backend = conn.get_database_backend();
    // Every column of the entity is bound for each row.
    let columns = NonZeroUsize::new(Column::iter().count()).unwrap_or(NonZeroUsize::MIN);
    let per_statement = items_per_statement(backend, columns).get();
    for chunk in accounts.chunks(per_statement) {
        insert_keeping_ids(
            conn,
            Entity::insert_many(chunk.iter().map(row)).build(backend),
        )
        .await?;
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
            EmailStanding::AwaitingActivation
            | EmailStanding::Unchecked
            | EmailStanding::Assumed => None,
        }),
        pending_email: Set(None),
        password_hash: Set(account.password_hash.clone()),
        status: Set(account.status.as_str().to_owned()),
        must_change_password: Set(account.must_change_password),
        session_version: Set(account.session_version),
        deleted_at: Set(None),
        purged_at: Set(None),
        created_at: Set(account.created_at),
        updated_at: Set(account.updated_at),
        // An imported account is never removed for not activating (47, 2026-12-10): a legacy
        // user who never proved the address keeps it until an activation, a reset or an
        // administrator opens it.
        registration_expires_at: Set(None),
        access_review_due: Set(false),
    }
}
