//! [`AccountStore::bump_session_version`]: "sign out everywhere", every live session of the held
//! account revoked with its session version.

use crate::accounts::{AccountStore, AccountStoreError, HoldsAccount, Result};
use crate::shared::SessionVersion;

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
        let (account, current) = {
            let account = held.held_mut();
            (account.id(), account.session_version())
        };
        let exhausted = || AccountStoreError::SessionVersionExhausted { account };
        let next = current.next().map_err(|_| exhausted())?;
        let stored = i64::try_from(next.value()).map_err(|_| exhausted())?;
        crate::accounts::rows::set_session_version(
            &held.transaction(),
            account,
            stored,
            held.read_at(),
        )
        .await?;
        // Every live session ends with the version: revoked in the same transaction.
        super::rows::revoke_live(
            &held.transaction(),
            account,
            held.read_at(),
            super::rows::LiveOf::Every,
        )
        .await?;
        held.held_mut().session_version = next;
        Ok(next)
    }
}
