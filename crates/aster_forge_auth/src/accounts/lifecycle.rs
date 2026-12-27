//! The account lifecycle as one explicit state machine (#676): an account's [`State`] (every
//! stored dimension a transition reads), the [`Event`]s that change it, and the only transition
//! function, [`next`]. It is pure: the flows lock the account, read its state, call [`next`],
//! answer each fact it asks for ([`Need`]) and call it again, then hand the [`Transition`] to
//! the account flows' executor, the only code that writes it.
//!
//! Every account flow runs through [`next`]: an administrator's batch
//! (`AccountFlows::administer_in`), a deletion (`AccountFlows::delete_account_in`), the release
//! of a deleted account's name (`AccountFlows::release_deleted_name_in`), the upkeep's removal
//! of an unactivated account (`AccountFlows::delete_unactivated`), the end of an access review
//! (`AccountFlows::finish_access_review`), registration, activation, the password reset, the
//! password change, the email change, account creation, invitations, the external sign-in and
//! the email-code and MFA proof steps.
//!
//! [`Decision::Need`] is how a decision depends on what the account's row doesn't hold: the
//! product's answer, whether a name is free, whether removing the second factors removed any.
//! [`next`] asks for each in the order the flow must learn it, and only when the decision
//! depends on it, so a flow learns exactly what it would have, in the same order. The [`Need`]
//! borrows the event's slot for the answer ([`Ask`]): an answer goes to the asked slot, of the
//! asked type, or doesn't compile.
//!
//! Products read it too: whether an action is possible for an account is
//! `next(State::Live(Live::of(&account, now)), &mut event)`. A preview is not an authorization:
//! a [`Decision`] (a [`Need`], or a [`Transition`] of a state read without the lock) decides
//! nothing; only the flow, under its locks and with the product's answers, does.

mod audit;
mod effect;
mod event;
#[cfg(feature = "invitations")]
pub mod invitation;
mod next;
mod state;
#[cfg(test)]
mod tests;
mod write;

pub use audit::{AccountEvent, AdminAction};
#[cfg(feature = "legacy-recovery-codes")]
pub use effect::LegacyRecoveryCodesRemoval;
pub use effect::{
    AddressStanding, Allowances, Audit, Decision, Effects, End, FactorRemoval, Hook, Links, Notice,
    Purge, Purpose, Reason, Refusal, ResetCredentials, Sessions, Transition, Write,
};
pub use event::{
    AddressCheck, AdminBatch, AdminChange, Ask, Delivery, Event, ExpiredRegistration, Holder,
    LinkBinding, MailedLink, NameAfterDeletion, NameClaim, Need, OtherWaysIn, PasswordChangeDue,
    Permission, SecondFactorsRemoval, SessionOrigin,
};
pub use next::{next, preview};
pub(crate) use state::restriction;
pub use state::{AccessReview, DeletedName, EmailChange, Live, Password, Standing, State, Window};
pub(crate) use write::AddressWrite;
