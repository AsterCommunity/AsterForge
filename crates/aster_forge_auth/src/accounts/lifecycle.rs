//! The account lifecycle as one explicit state machine (#676): an account's [`State`] (every
//! stored dimension a transition reads), every [`Event`] that can change it, and the only
//! transition function, [`next`]. It is pure: the flows lock the account, read its state, call
//! [`next`], learn each fact it asks for ([`Need`]) and call it again, then hand the
//! [`Transition`] to the account flows' executor, the only code that writes it.
//!
//! Products read it too: whether an action is possible for an account is
//! `next(State::Live(Live::of(&account, now)), &event)`.
//!
//! [`Decision::Need`] is how a decision depends on what the account's row doesn't hold: the
//! product's answer, whether a name is free, whether removing the second factors removed any.
//! [`next`] asks for each in the order the flow must learn it, and only when the decision
//! depends on it, so a flow learns exactly what it would have, in the same order.

mod audit;
mod effect;
mod event;
mod next;
mod state;
#[cfg(all(test, feature = "flows"))]
mod tests;
mod write;

pub use audit::{AccountEvent, AdminAction};
pub use effect::{
    AddressStanding, Audit, Decision, Effects, End, Hook, Links, Notice, Reason, Refusal, Sessions,
    Transition, Write,
};
pub use event::{
    AddressCheck, AdminBatch, AdminChange, Event, NameAfterDeletion, NameClaim, Need, OtherWaysIn,
};
pub use next::next;
pub use state::{DeletedName, Live, Password, Standing, State, Window};
#[cfg(feature = "flows")]
pub(crate) use write::AddressWrite;
