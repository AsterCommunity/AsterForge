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
use crate::accounts::lifecycle::Password;
use crate::accounts::list::StandingKind;
use crate::accounts::model::{Account, AccountStatus, EmailStanding};
use crate::credentials::PasswordHash;

/// What a change by the account flows writes to the account's row, besides `updated_at`.
pub(in crate::accounts) enum RowWrite<'a> {
    /// A password change made due or waived: the password becomes the given one, which differs
    /// only in whether a change is due.
    PasswordDue(Password),
    /// A temporary password: its hash and a password change due.
    TemporaryPassword { hash: &'a PasswordHash },
    /// Active or disabled.
    Status(AccountStatus),
    /// An account awaiting activation becomes assumed, and leaves its registration window.
    Activate,
    /// Another username.
    Rename(&'a str),
    /// The address is proven now (the row write's `now`), and the registration window ends.
    Prove,
    /// The address's proof is withdrawn (an administrator's): unchecked, the time of the proof
    /// cleared, and the registration window (gone for a proven account) cleared again.
    Unprove,
    /// The access review after a password reset is finished.
    FinishAccessReview,
    /// The account changed its own password: its hash, no change due.
    OwnPassword(&'a PasswordHash),
    /// A password reset by a mailed link: its hash, no change due, no address pending, the
    /// address proven now (the row write's `now`, which ends a registration window), and the
    /// access review due.
    Reset(&'a PasswordHash),
    /// The address an email change awaits confirmation for, or none.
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
                RowWrite::PasswordDue(to) => {
                    update.col_expr(Column::MustChangePassword, Expr::value(to.must_change()))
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
                RowWrite::Prove => update
                    .col_expr(
                        Column::EmailStanding,
                        Expr::value(StandingKind::Proven.as_str()),
                    )
                    .col_expr(Column::EmailProvenAt, Expr::value(now))
                    .col_expr(
                        Column::RegistrationExpiresAt,
                        Expr::value(Option::<DateTime<Utc>>::None),
                    ),
                RowWrite::Unprove => update
                    .col_expr(
                        Column::EmailStanding,
                        Expr::value(StandingKind::Unchecked.as_str()),
                    )
                    .col_expr(
                        Column::EmailProvenAt,
                        Expr::value(Option::<DateTime<Utc>>::None),
                    )
                    .col_expr(
                        Column::RegistrationExpiresAt,
                        Expr::value(Option::<DateTime<Utc>>::None),
                    ),
                RowWrite::FinishAccessReview => {
                    update.col_expr(Column::AccessReviewDue, Expr::value(false))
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
                RowWrite::OwnPassword(hash) => update
                    .col_expr(Column::PasswordHash, Expr::value(hash.as_str()))
                    .col_expr(Column::MustChangePassword, Expr::value(false)),
                RowWrite::Reset(hash) => update
                    .col_expr(Column::PasswordHash, Expr::value(hash.as_str()))
                    .col_expr(Column::MustChangePassword, Expr::value(false))
                    .col_expr(Column::PendingEmail, Expr::value(Option::<String>::None))
                    .col_expr(
                        Column::EmailStanding,
                        Expr::value(StandingKind::Proven.as_str()),
                    )
                    .col_expr(Column::EmailProvenAt, Expr::value(now))
                    .col_expr(
                        Column::RegistrationExpiresAt,
                        Expr::value(Option::<DateTime<Utc>>::None),
                    )
                    .col_expr(Column::AccessReviewDue, Expr::value(true)),
            }
        })
        .await?;
    Ok(())
}

impl RowWrite<'_> {
    /// The held `account` after this write reached its row at `now` (the write's `now`): the
    /// columns it set, as the account reads them.
    pub(in crate::accounts) fn apply(&self, account: &mut Account, now: DateTime<Utc>) {
        match self {
            Self::PasswordDue(to) => account.password = *to,
            Self::TemporaryPassword { .. } => account.password = Password::Temporary,
            Self::Status(status) => account.status = *status,
            Self::Activate => {
                account.standing = EmailStanding::Assumed;
                account.registration_expires_at = None;
            }
            Self::Rename(username) => (*username).clone_into(&mut account.username),
            Self::Prove => {
                account.standing = EmailStanding::Proven { at: now };
                account.registration_expires_at = None;
            }
            Self::Unprove => {
                account.standing = EmailStanding::Unchecked;
                account.registration_expires_at = None;
            }
            Self::FinishAccessReview => account.access_review_due = false,
            Self::OwnPassword(_) => account.password = Password::Set,
            Self::Reset(_) => {
                account.password = Password::Set;
                account.pending_email = false;
                account.standing = EmailStanding::Proven { at: now };
                account.registration_expires_at = None;
                account.access_review_due = true;
            }
            Self::PendingEmail(address) => account.pending_email = address.is_some(),
            Self::Email {
                address,
                proven_at,
                keep_awaiting,
            } => {
                (*address).clone_into(&mut account.email);
                account.pending_email = false;
                if !*keep_awaiting {
                    account.standing = match proven_at {
                        Some(at) => EmailStanding::Proven { at: *at },
                        None => EmailStanding::Assumed,
                    };
                }
            }
        }
    }
}
