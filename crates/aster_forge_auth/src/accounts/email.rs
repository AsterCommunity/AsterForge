//! The account store's side of an address change (feature `accounts`): the pending address of a
//! self-service change, and the new address, written under the account's lock. The account flows
//! decide when (`AccountFlows::request_email_change`, `confirm_email_change`, an administrator's
//! `AdminChange::Email`).

use super::rows::flow_writes as rows;
use super::rows::row_write::{self, RowWrite};
use super::{AccountStore, HoldsAccount, Result};
use aster_forge_validation::email::NormalizedEmail;

impl AccountStore {
    /// Whether another live account has `address`, by a locking read (shared, as `create_row`'s), so
    /// `MySQL` answers from the current rows and not the transaction's snapshot.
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

    /// Sets (or clears) the address an email change of the held account awaits confirmation for.
    pub(crate) async fn set_pending_email_in<H: HoldsAccount>(
        &self,
        held: &mut H,
        address: Option<&NormalizedEmail>,
    ) -> Result<()> {
        let id = held.held().id();
        let write = RowWrite::PendingEmail(address.map(NormalizedEmail::as_str));
        row_write::write(&held.transaction(), id, &write, held.read_at()).await?;
        held.held_mut().pending_email = address.is_some();
        Ok(())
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
