//! Sign-out from the tokens a browser holds (#732): the session the access token names, or, the
//! access token expired, the one its refresh token names.

use aster_forge_db::lock::LockedOne;
use aster_forge_db::transaction::with_transaction;
use sea_orm::EntityTrait as _;
use sea_orm::sea_query::Expr;

use super::entity::{self as session, Column};
use super::{Sessions, rows};
use crate::accounts::{Account, Result};
use crate::tokens::AuthTokenType;
use crate::{AccountId, AuthConnection};

impl Sessions {
    /// Revokes the session `access` names, else the one `refresh` names (each verified, any
    /// age within its own expiry), in a transaction of its own: the account locked, then the
    /// session's row (`rows::lock`), then revoked if it is live (`rows::is_live`). The account
    /// whose session was revoked now, as that lock read it; `None` for no valid token, a session
    /// that is gone, revoked or otherwise ended, or a token whose subject is not the session's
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
    ) -> Result<Option<Account>> {
        let tokens = &self.tokens().verifier;
        let checked = access
            .and_then(|token| tokens.verify(token, AuthTokenType::Access).ok())
            .or_else(|| {
                refresh.and_then(|token| tokens.verify(token, AuthTokenType::Refresh).ok())
            });
        let Some(claims) = checked.map(crate::tokens::VerifiedToken::into_claims) else {
            return Ok(None);
        };
        let Some(row) = session::Entity::find_by_id(claims.sid.as_str().to_owned())
            .one(self.db())
            .await?
        else {
            return Ok(None);
        };
        let account = AccountId::new(row.account_id);
        with_transaction(&AuthConnection::new(self.db()), async |auth| {
            let txn = auth.transaction();
            let Some((locked, now)) =
                crate::accounts::rows::lock(&txn, self.clock(), account).await?
            else {
                return Ok(None);
            };
            if claims.sub != locked.public_id() {
                return Ok(None);
            }
            let LockedOne::Found(row) = rows::lock(&txn, &claims.sid).await? else {
                return Ok(None);
            };
            let row = row.into_row();
            if !rows::is_live(&row, &locked, now) {
                return Ok(None);
            }
            rows::update_locked(&row.id)
                .col_expr(Column::RevokedAt, Expr::value(Some(now)))
                .exec(&txn)
                .await?;
            Ok(Some(locked))
        })
        .await
    }
}
