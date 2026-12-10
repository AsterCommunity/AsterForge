//! The account store's side of an address change (feature `flows`): the pending address of a
//! self-service change, and the new address, written under the account's lock. The account flows
//! decide when (`AccountFlows::request_email_change`, `confirm_email_change`, an administrator's
//! `AdminChange::Email`).

use super::model::EmailStanding;
use super::rows::flow_writes::{self as rows, RowWrite};
use super::{AccountStore, AccountStoreError, HoldsAccount, Result};
use aster_forge_validation::email::NormalizedEmail;

/// What writing a new address did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddressWrite {
    /// The account has the address.
    Done,
    /// Another account has it: nothing was written (on `PostgreSQL` the transaction is aborted
    /// and must roll back).
    Taken,
}

impl AccountStore {
    /// Whether another live account has `address`, by a locking read (shared, as `create`'s), so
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
        rows::write(&held.transaction(), id, &write, held.read_at()).await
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

    /// Gives the held account `address`, nothing pending: proven now when its mailbox confirmed
    /// it (`proven`), else assumed (an administrator's change), an account awaiting activation or
    /// a claim keeping that standing. [`AddressWrite::Taken`] when the address's unique index
    /// refuses it: another account took it meanwhile.
    pub(crate) async fn set_email_in<H: HoldsAccount>(
        &self,
        held: &mut H,
        address: &NormalizedEmail,
        proven: bool,
    ) -> Result<AddressWrite> {
        let (id, at) = (held.held().id(), held.read_at());
        let keep_awaiting = !proven
            && matches!(
                held.held().standing(),
                EmailStanding::AwaitingActivation | EmailStanding::AwaitingClaim
            );
        let write = RowWrite::Email {
            address: address.as_str(),
            proven_at: proven.then_some(at),
            keep_awaiting,
        };
        match rows::write(&held.transaction(), id, &write, at).await {
            Ok(()) => {}
            Err(AccountStoreError::Database(error))
                if error.database_error_kind()
                    == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint) =>
            {
                return Ok(AddressWrite::Taken);
            }
            Err(error) => return Err(error),
        }
        let account = held.held_mut();
        address.as_str().clone_into(&mut account.email);
        if !keep_awaiting {
            account.standing = if proven {
                EmailStanding::Proven { at }
            } else {
                EmailStanding::Assumed
            };
        }
        Ok(AddressWrite::Done)
    }
}
