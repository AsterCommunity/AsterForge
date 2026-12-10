//! The account flows' writes of an account's row, each one row by its key, of an account the
//! transaction holds: an administrator's changes, a deletion's mark, and a password the owner
//! sets (the reset's write stays with the rows, as the reset proves the address too).

use aster_forge_db::lock::KeyOrdered;
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::QuerySelect as _;
use sea_orm::sea_query::Expr;
use sea_orm::sea_query::ExprTrait as _;
use sea_orm::sea_query::LockType;

use aster_forge_db::lock::supports_row_locks;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

use super::entity::{Column, Entity};
use crate::AccountId;
use crate::accounts::error::Result;
use crate::accounts::list::StandingKind;
use crate::accounts::model::AccountStatus;
use crate::credentials::PasswordHash;

/// What a change by the account flows writes to the account's row, besides `updated_at`.
pub(in crate::accounts) enum RowWrite<'a> {
    /// A password change is due.
    RequirePasswordChange,
    /// A temporary password: its hash and a password change due; an account awaiting a claim
    /// becomes assumed (`claimed`).
    TemporaryPassword {
        hash: &'a PasswordHash,
        claimed: bool,
    },
    /// Active or disabled.
    Status(AccountStatus),
    /// An account awaiting activation becomes assumed, and leaves its registration window.
    Activate,
    /// Another username.
    Rename(&'a str),
    /// The account changed its own password: its hash, no change due.
    OwnPassword(&'a PasswordHash),
    /// "Reset sign-in": no password, no change due, nothing pending, awaiting a claim.
    ResetSignIn,
    /// A claim through an external identity, without a proof of the address: assumed.
    ClaimedAssumed,
    /// The address an email change awaits confirmation for, or none.
    PendingEmail(Option<&'a str>),
    /// Another address, nothing pending: proven by its mailbox (`proven_at`), or assumed (an
    /// administrator's change; an account awaiting activation or a claim keeps that standing).
    Email {
        address: &'a str,
        proven_at: Option<DateTime<Utc>>,
        keep_awaiting: bool,
    },
}

/// Writes `write` to the row of the account `id`, which the transaction holds, at `now`.
pub(in crate::accounts) async fn write(
    txn: &impl InTransaction,
    id: AccountId,
    write: &RowWrite<'_>,
    now: DateTime<Utc>,
) -> Result<()> {
    KeyOrdered::rows(Entity::find_by_id(id.get()))
        .update(txn, |update| {
            let update = update.col_expr(Column::UpdatedAt, Expr::value(now));
            match write {
                RowWrite::RequirePasswordChange => {
                    update.col_expr(Column::MustChangePassword, Expr::value(true))
                }
                RowWrite::TemporaryPassword { hash, claimed } => {
                    let update = update
                        .col_expr(Column::PasswordHash, Expr::value(hash.as_str()))
                        .col_expr(Column::MustChangePassword, Expr::value(true));
                    if *claimed {
                        update.col_expr(
                            Column::EmailStanding,
                            Expr::value(StandingKind::Assumed.as_str()),
                        )
                    } else {
                        update
                    }
                }
                RowWrite::Status(status) => {
                    update.col_expr(Column::Status, Expr::value(status.as_str()))
                }
                RowWrite::Activate => update
                    .col_expr(
                        Column::EmailStanding,
                        Expr::value(StandingKind::Assumed.as_str()),
                    )
                    .col_expr(
                        Column::RegistrationExpiresAt,
                        Expr::value(Option::<DateTime<Utc>>::None),
                    ),
                RowWrite::Rename(username) => {
                    update.col_expr(Column::Username, Expr::value(*username))
                }
                RowWrite::PendingEmail(address) => update.col_expr(
                    Column::PendingEmail,
                    Expr::value(address.map(str::to_owned)),
                ),
                RowWrite::Email {
                    address,
                    proven_at,
                    keep_awaiting,
                } => {
                    let update = update
                        .col_expr(Column::Email, Expr::value(*address))
                        .col_expr(Column::PendingEmail, Expr::value(Option::<String>::None));
                    if *keep_awaiting {
                        update
                    } else {
                        let standing = if proven_at.is_some() {
                            StandingKind::Proven
                        } else {
                            StandingKind::Assumed
                        };
                        update
                            .col_expr(Column::EmailStanding, Expr::value(standing.as_str()))
                            .col_expr(Column::EmailProvenAt, Expr::value(*proven_at))
                    }
                }
                RowWrite::ResetSignIn => update
                    .col_expr(Column::PasswordHash, Expr::value(Option::<String>::None))
                    .col_expr(Column::MustChangePassword, Expr::value(false))
                    .col_expr(Column::PendingEmail, Expr::value(Option::<String>::None))
                    .col_expr(
                        Column::EmailStanding,
                        Expr::value(StandingKind::AwaitingClaim.as_str()),
                    )
                    .col_expr(
                        Column::EmailProvenAt,
                        Expr::value(Option::<DateTime<Utc>>::None),
                    )
                    .col_expr(
                        Column::RegistrationExpiresAt,
                        Expr::value(Option::<DateTime<Utc>>::None),
                    ),
                RowWrite::ClaimedAssumed => update.col_expr(
                    Column::EmailStanding,
                    Expr::value(StandingKind::Assumed.as_str()),
                ),
                RowWrite::OwnPassword(hash) => update
                    .col_expr(Column::PasswordHash, Expr::value(hash.as_str()))
                    .col_expr(Column::MustChangePassword, Expr::value(false)),
            }
        })
        .await?;
    Ok(())
}

/// Whether an account row, live or deleted, has `username`: a locking read (shared), as
/// `create`'s, so `MySQL` answers from the current row and not the transaction's snapshot. The
/// caller claimed the name first, so a concurrent writer of it waits for this transaction.
pub(in crate::accounts) async fn name_taken(
    txn: &impl InTransaction,
    username: &str,
) -> Result<bool> {
    super::exists_shared(txn, Column::Username.eq(username)).await
}

/// Marks the account `id`, which the transaction holds, deleted at `now`: what signs in or
/// reaches it goes (address, standing, hash, pending address, window, review), the status is
/// disabled, and the name is kept (`released: None`) or replaced by the unparsable `~<id>`.
/// The row stays, for the keys that point at it (authorship, audit).
pub(in crate::accounts) async fn mark_deleted(
    txn: &impl InTransaction,
    id: AccountId,
    released: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    let none = || Expr::value(Option::<String>::None);
    KeyOrdered::rows(Entity::find_by_id(id.get()))
        .update(txn, |update| {
            let update = update
                .col_expr(Column::DeletedAt, Expr::value(now))
                .col_expr(Column::Email, none())
                .col_expr(Column::EmailStanding, none())
                .col_expr(
                    Column::EmailProvenAt,
                    Expr::value(Option::<DateTime<Utc>>::None),
                )
                .col_expr(Column::PendingEmail, none())
                .col_expr(Column::PasswordHash, none())
                .col_expr(
                    Column::Status,
                    Expr::value(AccountStatus::Disabled.as_str()),
                )
                .col_expr(Column::MustChangePassword, Expr::value(false))
                .col_expr(
                    Column::RegistrationExpiresAt,
                    Expr::value(Option::<DateTime<Utc>>::None),
                )
                .col_expr(Column::AccessReviewDue, Expr::value(false))
                .col_expr(Column::UpdatedAt, Expr::value(now));
            match released {
                Some(name) => update.col_expr(Column::Username, Expr::value(name)),
                None => update,
            }
        })
        .await?;
    Ok(())
}

/// Replaces the kept name of the deleted account `id`, which the transaction holds, by `name`.
/// Whether it wrote (the name was not released yet).
pub(in crate::accounts) async fn release_name(
    txn: &impl InTransaction,
    id: AccountId,
    name: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let written = KeyOrdered::rows(Entity::find_by_id(id.get()))
        .recheck(
            sea_orm::Condition::all()
                .add(Column::DeletedAt.is_not_null())
                .add(Column::Username.ne(name)),
        )
        .update(txn, |update| {
            update
                .col_expr(Column::Username, Expr::value(name))
                .col_expr(Column::UpdatedAt, Expr::value(now))
        })
        .await?;
    Ok(written == 1)
}

/// Deletes every session and pending sign-in of the account `id`, which the transaction holds:
/// a deleted account has none (their rows would otherwise stay, keyed to it, until the cleanup).
pub(in crate::accounts) async fn delete_sessions(
    txn: &impl InTransaction,
    id: AccountId,
) -> Result<u64> {
    use crate::accounts::entity::{pending_sign_in, session};
    let sessions =
        KeyOrdered::rows(session::Entity::find().filter(session::Column::AccountId.eq(id.get())))
            .delete(txn)
            .await?;
    let pending = KeyOrdered::rows(
        pending_sign_in::Entity::find().filter(pending_sign_in::Column::AccountId.eq(id.get())),
    )
    .delete(txn)
    .await?;
    Ok(sessions + pending)
}

/// Whether a live account other than `id` has `address`, by a locking read (shared).
pub(in crate::accounts) async fn address_taken(
    txn: &impl InTransaction,
    id: AccountId,
    address: &str,
) -> Result<bool> {
    super::exists_shared(txn, Column::Email.eq(address).and(Column::Id.ne(id.get()))).await
}

/// The address an email change of the account `id`, which the transaction holds, awaits
/// confirmation for.
pub(in crate::accounts) async fn pending_email(
    txn: &impl InTransaction,
    id: AccountId,
) -> Result<Option<String>> {
    let mut select = Entity::find_by_id(id.get());
    if supports_row_locks(txn.get_database_backend()) {
        // A current read: `MySQL` answers from the row, not the transaction's snapshot.
        select = select.lock(LockType::Share);
    }
    Ok(select.one(txn).await?.and_then(|row| row.pending_email))
}

/// Whether a live account other than `id` has `address`, by a plain read: no lock taken, none
/// waited on.
pub(in crate::accounts) async fn address_in_use(
    txn: &impl InTransaction,
    id: AccountId,
    address: &str,
) -> Result<bool> {
    Ok(Entity::find()
        .filter(Column::Email.eq(address).and(Column::Id.ne(id.get())))
        .one(txn)
        .await?
        .is_some())
}
