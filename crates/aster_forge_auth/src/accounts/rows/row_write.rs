//! The account's row writes the lifecycle's executor makes ([`RowWrite`]), each one row by its key,
//! of an account the transaction holds.

use aster_forge_db::lock::KeyOrdered;
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::EntityTrait as _;
use sea_orm::sea_query::Expr;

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
    /// A temporary password: its hash and a password change due.
    TemporaryPassword { hash: &'a PasswordHash },
    /// Active or disabled.
    Status(AccountStatus),
    /// An account awaiting activation becomes assumed, and leaves its registration window.
    Activate,
    /// Another username.
    Rename(&'a str),
    /// The account changed its own password: its hash, no change due.
    #[cfg(feature = "flows")]
    OwnPassword(&'a PasswordHash),
    /// The address an email change awaits confirmation for, or none.
    #[cfg(feature = "flows")]
    PendingEmail(Option<&'a str>),
    /// Another address, nothing pending: proven by its mailbox (`proven_at`), or assumed (an
    /// administrator's change; an account awaiting activation keeps that standing).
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
                RowWrite::TemporaryPassword { hash } => update
                    .col_expr(Column::PasswordHash, Expr::value(hash.as_str()))
                    .col_expr(Column::MustChangePassword, Expr::value(true)),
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
                #[cfg(feature = "flows")]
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
                #[cfg(feature = "flows")]
                RowWrite::OwnPassword(hash) => update
                    .col_expr(Column::PasswordHash, Expr::value(hash.as_str()))
                    .col_expr(Column::MustChangePassword, Expr::value(false)),
            }
        })
        .await?;
    Ok(())
}
