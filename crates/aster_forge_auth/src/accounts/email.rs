//! The account store's reads for an address change (feature `accounts`): whether another account
//! has the address, and the pending address of a self-service change, under the account's lock.
//! The writes are the lifecycle's (`Write::PendingEmail`, `Write::Email`), through
//! `AccountStore::write_in`.

use super::rows::flow_writes as rows;
use super::{AccountStore, HoldsAccount, Result};
use aster_forge_validation::email::NormalizedEmail;

impl AccountStore {
    /// Whether another live account has `address`, by a locking read (shared, as `create_row`'s), so
    /// the rows it finds cannot change before the transaction ends.
    pub(crate) async fn address_taken_in<H: HoldsAccount>(
        &self,
        held: &H,
        address: &NormalizedEmail,
    ) -> Result<bool> {
        rows::address_taken(&held.transaction(), held.held().id(), address.as_str()).await
    }

    /// Whether another live account has `address`, by a plain read that takes no lock and waits
    /// on none: for a request, whose answer and writes don't depend on it (the confirmation checks
    /// again with [`Self::address_taken_in`]).
    pub(crate) async fn address_in_use_in<H: HoldsAccount>(
        &self,
        held: &H,
        address: &NormalizedEmail,
    ) -> Result<bool> {
        rows::address_in_use(&held.transaction(), held.held().id(), address.as_str()).await
    }

    /// The address an email change of the held account awaits confirmation for, by a current
    /// (locking) read of its row, whatever the transaction read before; `None` when none does (or the stored one no longer parses). Shown only: it holds
    /// nothing, as another account may take it until the change is confirmed.
    pub(crate) async fn pending_email_in<H: HoldsAccount>(
        &self,
        held: &H,
    ) -> Result<Option<NormalizedEmail>> {
        let pending = rows::pending_email(&held.transaction(), held.held().id()).await?;
        Ok(pending.and_then(|address| NormalizedEmail::parse(&address).ok()))
    }
}
