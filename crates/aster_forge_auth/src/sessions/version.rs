//! [`AccountStore::bump_session_version`]: "sign out everywhere", every live session of the held
//! account revoked with its session version.

use crate::SessionVersion;
use crate::accounts::{AccountStore, AccountStoreError, HoldsAccount, Result};

impl AccountStore {
    /// Ends every session of the held account ("sign out everywhere": every live session row is
    /// revoked in this transaction), and every first factor that passed but has no session yet: the
    /// account's own [`Held`](crate::accounts::Held), or an administrator's
    /// [`AdminHeld`](crate::accounts::AdminHeld) (its target). Returns the new version, which the
    /// held account has too.
    ///
    /// # Errors
    ///
    /// [`AccountStoreError::SessionVersionExhausted`] or [`AccountStoreError::Database`]; nothing
    /// was written.
    pub async fn bump_session_version<H: HoldsAccount>(
        &self,
        held: &mut H,
    ) -> Result<SessionVersion> {
        advance(held, super::rows::LiveOf::Every).await
    }
}

/// Moves the held account's session version on and revokes `which` of its live sessions with it,
/// in the same transaction. Returns the new version, which the held account has too.
pub(super) async fn advance<H: HoldsAccount>(
    held: &mut H,
    which: super::rows::LiveOf<'_>,
) -> Result<SessionVersion> {
    let (account, current) = {
        let account = held.held_mut();
        (account.id(), account.session_version())
    };
    // Either failure means the same thing: the version has no successor the column can hold.
    let (next, stored) = current
        .next()
        .ok()
        .and_then(|next| {
            i64::try_from(next.value())
                .ok()
                .map(|stored| (next, stored))
        })
        .ok_or(AccountStoreError::SessionVersionExhausted { account })?;
    crate::accounts::rows::set_session_version(
        &held.transaction(),
        account,
        stored,
        held.read_at(),
    )
    .await?;
    // The live sessions end with the version: revoked in the same transaction.
    super::rows::revoke_live(&held.transaction(), account, held.read_at(), which).await?;
    held.held_mut().session_version = next;
    Ok(next)
}
