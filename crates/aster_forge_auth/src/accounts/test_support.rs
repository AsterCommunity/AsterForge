//! Test support (feature `test-support`; enable it in `[dev-dependencies]` only, a release build
//! refuses it): accounts created for tests of the account store, the sessions and the sign-in,
//! which run without the account flows.

use super::{AccountStore, Created, CreatedRow, NewAccount, NewRow, Result};
use crate::AuthTxn;
use crate::stage::{NoAccount, Open};

/// Creates `new` in `auth`'s transaction through the store's one writer, as
/// `AccountFlows::create_account_in` does, without its actor, policy, hook or audit: for tests
/// only. A product, and its tests, create accounts through the account flows. It judges no actor
/// and asks no product, so it never answers [`Created::SignInAgain`] or [`Created::Refused`]; the
/// account comes back at the last stage of the
/// lock order, as the flow returns it.
///
/// # Errors
///
/// The account store's error; return it, so the transaction rolls back.
pub async fn create_account<'t>(
    store: &AccountStore,
    auth: AuthTxn<'t, Open, NoAccount>,
    new: NewAccount<'_>,
) -> Result<Created<'t>> {
    Ok(match store.create_row(auth, NewRow::from(new)).await? {
        CreatedRow::Held(created) => {
            Created::Held(super::NewlyCreated::new(created.into_held().advance()))
        }
        CreatedRow::UsernameTaken(_) => Created::UsernameTaken,
        CreatedRow::EmailTaken { taken, .. } => Created::EmailTaken(taken),
    })
}
