//! [`Sessions::carry_over_in`]: an account changed its own password, or finished its access
//! review, in one of its sessions; every other session ends, and that one goes on at the new
//! session version.

use aster_forge_db::lock::KeyOrdered;
use sea_orm::EntityTrait as _;
use sea_orm::sea_query::Expr;

use super::entity::{self as session, Column};
use super::lock::HeldSession;
use super::refresh::PairOf;
use super::{IssuedSession, Sessions, after, rows, version, version_column, whole_seconds};
use crate::accounts::{AccountStoreError, Result};
use crate::tokens::TokenLifetimes;

impl Sessions {
    /// Moves the held account's session version on, ending every other session of both kinds
    /// (and every first factor that passed but has no session yet, as a version bump does), and
    /// carries `held`'s own session over to the new version: its row gets the version, the
    /// restriction the held account has now (a due password change first, then a due access
    /// review: one no longer due lifts its restriction, one still due keeps it) and a new pair
    /// living `lifetimes`, which it returns. The old pair names the old version, so it no longer
    /// works; its refresh token is refused as ended, not as reused. The session's sign-in time
    /// stays.
    ///
    /// One mechanism for "everything else ends": the version, which the products' own
    /// version-bound credentials (a WOPI token, a launcher's token) check too; revoking the other
    /// rows by key would leave those alive.
    pub(crate) async fn carry_over_in(
        &self,
        held: &mut HeldSession<'_>,
        lifetimes: TokenLifetimes,
    ) -> Result<IssuedSession> {
        let session = held.session().clone();
        version::advance(held.held_mut(), rows::LiveOf::AllBut(&session)).await?;
        let lock = held.held();
        let account = lock.account();
        let now = whole_seconds(lock.locked_at())?;
        let refresh_jti = self
            .tokens
            .signer
            .next_refresh_jti()
            .map_err(AccountStoreError::Signing)?;
        let restriction = rows::restriction_for(account);
        let access = after(now, lifetimes.access.get::<i64>())?;
        let refresh = after(now, lifetimes.refresh.get::<i64>())?;
        let pair = PairOf {
            account,
            session: &session,
            restriction,
        };
        let tokens = self
            .tokens
            .signer
            .sign_pair(&pair.claims(refresh_jti.clone(), now, access, refresh))
            .map_err(AccountStoreError::Signing)?;
        let version = version_column(account)?;
        KeyOrdered::rows(session::Entity::find_by_id(session.as_str().to_owned()))
            .update(&lock.auth().transaction(), |update| {
                update
                    .col_expr(Column::SessionVersion, Expr::value(version))
                    .col_expr(
                        Column::Restriction,
                        Expr::value(rows::restriction_name(restriction)),
                    )
                    .col_expr(
                        Column::CurrentRefreshJti,
                        Expr::value(Some(refresh_jti.as_str().to_owned())),
                    )
                    .col_expr(Column::CurrentIssuedAt, Expr::value(Some(now)))
                    .col_expr(Column::CurrentAccessExpiresAt, Expr::value(Some(access)))
                    .col_expr(Column::RefreshExpiresAt, Expr::value(refresh))
                    .col_expr(
                        Column::PreviousRefreshJti,
                        Expr::value(Option::<String>::None),
                    )
                    .col_expr(Column::RotatedAt, Expr::value(Some(now)))
            })
            .await?;
        aster_forge_logging::debug!("session carried over to a new session version");
        Ok(IssuedSession {
            session,
            account: lock.account().clone(),
            restriction,
            tokens,
        })
    }
}
