//! The session rows as the account's locks and the session store read and write them.

use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait as _, Condition, ConnectionTrait, EntityTrait as _, QueryFilter as _};

use super::entity::{self as session, Column};
use crate::accounts::error::Result;
use crate::accounts::model::Account;
use crate::{AccountId, Restriction, SessionId};

/// The stored name of `restriction`.
pub(in crate::accounts) const fn restriction_name(restriction: Restriction) -> &'static str {
    match restriction {
        Restriction::None => "none",
        Restriction::MustChangePassword => "must_change_password",
        Restriction::ReviewAccess => "review_access",
    }
}

/// The restriction a stored name stands for; `None` for anything the store never wrote.
pub(in crate::accounts) fn restriction_of(name: &str) -> Option<Restriction> {
    match name {
        "none" => Some(Restriction::None),
        "must_change_password" => Some(Restriction::MustChangePassword),
        "review_access" => Some(Restriction::ReviewAccess),
        _ => None,
    }
}

/// The restriction a new session of `account` gets: fixed at issue, from the account.
pub(in crate::accounts) const fn restriction_for(account: &Account) -> Restriction {
    if account.must_change_password() {
        Restriction::MustChangePassword
    } else {
        Restriction::None
    }
}

/// Whether `row` is a live session of `account` at `now`: not revoked, not expired, issued at the
/// account's current version, and the account may sign in.
pub(in crate::accounts) fn is_live(
    row: &session::Model,
    account: &Account,
    now: DateTime<Utc>,
) -> bool {
    row.account_id == account.id().get()
        && row.revoked_at.is_none()
        && now < row.refresh_expires_at
        && u64::try_from(row.session_version).ok() == Some(account.session_version().value())
        && account.may_sign_in()
}

/// Locks the session row `id` (`FOR UPDATE` on `PostgreSQL` and `MySQL`; `SQLite` holds the
/// writer lock) and reads it, after the account's lock.
pub(in crate::accounts) async fn lock<'t>(
    txn: &'t impl InTransaction,
    id: &SessionId,
) -> Result<LockedOne<'t, session::Model>> {
    Ok(session::Entity::find_by_id(id.as_str().to_owned())
        .one_for_update(txn)
        .await?)
}

/// Revokes every live session of `account` at `now`, under the account's lock: the rows a version
/// bump ends. The cleanup takes an account's lock before its rows and skips a held account, so
/// the two never wait for each other.
pub(in crate::accounts) async fn revoke_live(
    conn: &impl ConnectionTrait,
    account: AccountId,
    now: DateTime<Utc>,
    except: Option<&SessionId>,
) -> Result<u64> {
    let mut live = Condition::all()
        .add(Column::AccountId.eq(account.get()))
        .add(Column::RevokedAt.is_null())
        .add(Column::RefreshExpiresAt.gt(now));
    if let Some(except) = except {
        live = live.add(Column::Id.ne(except.as_str()));
    }
    let revoked = session::Entity::update_many()
        .col_expr(Column::RevokedAt, Expr::value(Some(now)))
        .filter(live)
        .exec(conn)
        .await?;
    Ok(revoked.rows_affected)
}
