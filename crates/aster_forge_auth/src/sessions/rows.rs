//! The session rows as the account's locks and the session store read and write them.

use aster_forge_db::lock::{LockedOne, LockingSelect as _};
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, Condition, ConnectionTrait, EntityTrait as _, PaginatorTrait as _,
    QueryFilter as _, UpdateMany,
};

use super::SessionCredential;
use super::entity::{self as session, Column};
use crate::accounts::Account;
use crate::accounts::Result;
use crate::tokens::Restriction;
use crate::{AccountId, RefreshJti, SessionId};

/// The stored name of `restriction`.
pub(super) const fn restriction_name(restriction: Restriction) -> &'static str {
    match restriction {
        Restriction::None => "none",
        Restriction::MustChangePassword => "must_change_password",
        Restriction::ReviewAccess => "review_access",
    }
}

/// The restriction a stored name stands for; `None` for anything the store never wrote.
pub(super) fn restriction_of(name: &str) -> Option<Restriction> {
    match name {
        "none" => Some(Restriction::None),
        "must_change_password" => Some(Restriction::MustChangePassword),
        "review_access" => Some(Restriction::ReviewAccess),
        _ => None,
    }
}

/// The restriction a new session of `account` gets: fixed at issue, from the account, by the
/// lifecycle's one rule (`Live::restriction`: a due password change first, then a due access
/// review).
pub(super) const fn restriction_for(account: &Account) -> Restriction {
    crate::accounts::lifecycle::restriction(
        account.must_change_password(),
        crate::accounts::lifecycle::AccessReview::of(account),
    )
}

/// The stored name of `credential`.
pub(super) const fn credential_name(credential: SessionCredential) -> &'static str {
    match credential {
        SessionCredential::Browser => "browser",
        SessionCredential::Bearer => "bearer",
    }
}

/// The credential a stored name stands for; `None` for anything the store never wrote.
pub(super) fn credential_of(name: &str) -> Option<SessionCredential> {
    match name {
        "browser" => Some(SessionCredential::Browser),
        "bearer" => Some(SessionCredential::Bearer),
        _ => None,
    }
}

/// A browser session's current pair, as its row keeps it to sign the same pair again.
pub(super) struct CurrentPair {
    /// The current refresh token's id.
    pub(super) jti: RefreshJti,
    /// When the pair was issued.
    pub(super) issued_at: DateTime<Utc>,
    /// When its access token expires.
    pub(super) access_expires_at: DateTime<Utc>,
}

/// `row`'s current pair; `None` when a column is missing or invalid (a corrupt browser row, or a
/// bearer row).
pub(super) fn current_pair(row: &session::Model) -> Option<CurrentPair> {
    Some(CurrentPair {
        jti: RefreshJti::new(row.current_refresh_jti.clone()?).ok()?,
        issued_at: row.current_issued_at?,
        access_expires_at: row.current_access_expires_at?,
    })
}

/// Whether `row` itself is live at `now`: not revoked, and not past its refresh expiry. The
/// session's half of [`is_live`]; [`live_rows`] is the same in SQL and [`ended_rows`] its
/// negation, so change the three together.
fn row_live(row: &session::Model, now: DateTime<Utc>) -> bool {
    row.revoked_at.is_none() && now < row.refresh_expires_at
}

/// The rows [`row_live`] accepts at `now`, in SQL: every read and revoke of live rows starts here.
pub(super) fn live_rows(now: DateTime<Utc>) -> Condition {
    Condition::all()
        .add(Column::RevokedAt.is_null())
        .add(Column::RefreshExpiresAt.gt(now))
}

/// The rows [`row_live`] refuses at `now`, in SQL: what the cleanup deletes. A revoked row stays
/// revoked, and an expired one can no longer be refreshed, so an ended row never lives again.
pub(super) fn ended_rows(now: DateTime<Utc>) -> Condition {
    Condition::any()
        .add(Column::RevokedAt.is_not_null())
        .add(Column::RefreshExpiresAt.lte(now))
}

/// Whether `row` is a live session of `account` at `now`: the row is live ([`row_live`]), issued
/// at the account's current version, and the account may sign in. [`count_live`] is the same rule
/// in SQL: change the two together (`tests/sessions/count.rs` runs each clause through both).
pub(super) fn is_live(row: &session::Model, account: &Account, now: DateTime<Utc>) -> bool {
    row.account_id == account.id().get()
        && row_live(row, now)
        && u64::try_from(row.session_version).ok() == Some(account.session_version().value())
        && account.may_sign_in()
}

/// How many sessions of `credential` are live at `now`, by [`is_live`]'s rule in one statement on
/// `conn`: the row is live ([`live_rows`]), and its account is live, may sign in and is still at
/// the session's version (the account's half is `accounts::rows`', since its entity is private
/// there).
pub(super) async fn count_live(
    conn: &impl ConnectionTrait,
    credential: SessionCredential,
    now: DateTime<Utc>,
) -> Result<u64> {
    Ok(session::Entity::find()
        .filter(Column::Kind.eq(credential_name(credential)))
        .filter(live_rows(now))
        .filter(crate::accounts::rows::of_accounts_at_their_version())
        .count(conn)
        .await?)
}

/// Locks the session row `id` (`FOR UPDATE` on `PostgreSQL` and `MySQL`; `SQLite` holds the
/// writer lock) and reads it, after the account's lock.
pub(super) async fn lock<'t>(
    txn: &'t impl InTransaction,
    id: &SessionId,
) -> Result<LockedOne<'t, session::Model>> {
    Ok(session::Entity::find_by_id(id.as_str().to_owned())
        .one_for_update(txn)
        .await?)
}

/// The `UPDATE` of the session row `id`, by its full primary key, to which a caller adds its
/// columns and any fence. #543's one-row exemption: every caller runs it in its auth transaction
/// on a row [`lock`] locked, after the account's lock, so it locks no other row and keeps the
/// documented order.
pub(crate) fn update_locked(id: &str) -> UpdateMany<session::Entity> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one session row by its full primary key, under the row lock `rows::lock` took after the account's lock"
    )]
    let update = session::Entity::update_many();
    update.filter(Column::Id.eq(id))
}

/// Which of an account's live sessions [`revoke_live`] ends.
pub(super) enum LiveOf<'a> {
    /// All of them, of both kinds: a version bump.
    Every,
    /// The browser sessions but this one: sign out other devices.
    BrowserBut(&'a SessionId),
    /// The bearer sessions: a launcher's sign out.
    Bearer,
    /// All of them, of both kinds, but this one: the account changed its own password in it.
    AllBut(&'a SessionId),
}

/// Revokes `which` of the live sessions of `account` at `now`, under the account's lock. The cleanup takes an account's lock before its rows and skips a held account, so
/// the two never wait for each other.
pub(super) async fn revoke_live(
    conn: &impl ConnectionTrait,
    account: AccountId,
    now: DateTime<Utc>,
    which: LiveOf<'_>,
) -> Result<u64> {
    let mut live = live_rows(now).add(Column::AccountId.eq(account.get()));
    match which {
        LiveOf::Every => {}
        LiveOf::BrowserBut(except) => {
            live = live
                .add(Column::Kind.eq(credential_name(SessionCredential::Browser)))
                .add(Column::Id.ne(except.as_str()));
        }
        LiveOf::Bearer => {
            live = live.add(Column::Kind.eq(credential_name(SessionCredential::Bearer)));
        }
        LiveOf::AllBut(except) => {
            live = live.add(Column::Id.ne(except.as_str()));
        }
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
    )]
    let revoked = session::Entity::update_many()
        .col_expr(Column::RevokedAt, Expr::value(Some(now)))
        .filter(live)
        .exec(conn)
        .await?;
    Ok(revoked.rows_affected)
}
