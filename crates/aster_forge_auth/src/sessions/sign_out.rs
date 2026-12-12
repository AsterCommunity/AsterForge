//! Sign-out from the tokens a browser holds (#732): the session the access token names, or, the
//! access token expired, the one its refresh token names.

use aster_forge_db::transaction::{InTransaction, with_transaction};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait as _, DbErr, EntityTrait as _, QueryFilter as _};

use super::Sessions;
use super::entity::{self as session, Column};
use crate::accounts::Result;
use crate::tokens::AuthTokenType;
use crate::{AccountId, AuthConnection};

impl Sessions {
    /// Revokes the session `access` names, else the one `refresh` names (each verified, any
    /// age within its own expiry), in a transaction of its own: the account locked, then the
    /// row revoked if it is not already. Whether a session was revoked now; `false` for no valid
    /// token, a session that is gone or revoked, or a token whose subject is not the session's
    /// account.
    ///
    /// # Errors
    ///
    /// [`crate::accounts::AccountStoreError::Clock`] and
    /// [`crate::accounts::AccountStoreError::Database`]: nothing was revoked.
    pub(crate) async fn revoke_presented(
        &self,
        access: Option<&str>,
        refresh: Option<&str>,
    ) -> Result<bool> {
        let tokens = &self.tokens().verifier;
        let checked = access
            .and_then(|token| tokens.verify(token, AuthTokenType::Access).ok())
            .or_else(|| {
                refresh.and_then(|token| tokens.verify(token, AuthTokenType::Refresh).ok())
            });
        let Some(claims) = checked.map(crate::tokens::VerifiedToken::into_claims) else {
            return Ok(false);
        };
        let Some(row) = session::Entity::find_by_id(claims.sid.as_str().to_owned())
            .one(self.db())
            .await?
        else {
            return Ok(false);
        };
        let account = AccountId::new(row.account_id);
        with_transaction(&AuthConnection::new(self.db()), async |auth| {
            let txn = auth.transaction();
            let Some((locked, now)) =
                crate::accounts::rows::lock(&txn, self.clock(), account).await?
            else {
                return Ok(false);
            };
            if claims.sub != locked.public_id() {
                return Ok(false);
            }
            Ok(revoke_row(&txn, claims.sid.as_str(), account, now).await?)
        })
        .await
    }
}

/// Revokes the session `id` of `account` unless it is already revoked, under the account lock the
/// caller's transaction holds; whether it did.
async fn revoke_row(
    txn: &impl InTransaction,
    id: &str,
    account: AccountId,
    now: DateTime<Utc>,
) -> std::result::Result<bool, DbErr> {
    #[expect(
        clippy::disallowed_methods,
        reason = "#543 one-row exemption: one session by its full primary key, fenced on its account and revoked_at, under the account lock the caller holds"
    )]
    let revoked = session::Entity::update_many()
        .col_expr(Column::RevokedAt, Expr::value(Some(now)))
        .filter(Column::Id.eq(id))
        .filter(Column::AccountId.eq(account.get()))
        .filter(Column::RevokedAt.is_null())
        .exec(txn)
        .await?;
    Ok(revoked.rows_affected == 1)
}
