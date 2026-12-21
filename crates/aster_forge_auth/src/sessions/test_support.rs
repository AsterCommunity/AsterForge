//! A bearer session minted for product tests (feature `test-support`; enable it in
//! `[dev-dependencies]` only).

use super::{BearerIssue, BearerSessions, Sessions, SignedIn};
use crate::accounts::lifecycle::SessionOrigin;
use crate::accounts::{AccountLock, AccountStore, AccountStoreError};
use crate::stage::{Mfa, NoAccount, Open};
use crate::tokens::TokenLifetime;
use crate::{AccountId, AuthTxn};

/// Issues a live bearer session for the existing account `account` in `auth`'s transaction, as a
/// launcher's sign-in does, without the credential verifier, second factors, audit or product
/// hooks: for tests only. A product's migration or upgrade test that needs a session row as the
/// parent of its own `sid`-keyed table mints it here, with public APIs alone, instead of
/// reassembling the sign-in.
///
/// The account is locked through [`AccountStore::lock`] and [`Sessions::issue_bearer_in`] does
/// the rest, so the answer is the store's own: [`BearerIssue::Issued`] with the session, its
/// token and the account's lock (for the product's rows in the same transaction), or
/// [`BearerIssue::Restricted`] with nothing written. `None` when no live account has `account`'s
/// id; nothing was written.
///
/// # Errors
///
/// [`AccountStoreError`]; return it, so the transaction rolls back.
pub async fn issue_bearer<'t>(
    accounts: &AccountStore,
    sessions: &Sessions,
    auth: AuthTxn<'t, Open, NoAccount>,
    account: AccountId,
    lifetime: TokenLifetime,
    keep: BearerSessions,
) -> Result<Option<BearerIssue<'t>>, AccountStoreError> {
    let AccountLock::Held(held) = accounts.lock(auth, account).await? else {
        return Ok(None);
    };
    let signed_in = SignedIn::new(held.advance::<Mfa>(), SessionOrigin::SignIn);
    Ok(Some(
        sessions.issue_bearer_in(signed_in, lifetime, keep).await?,
    ))
}
