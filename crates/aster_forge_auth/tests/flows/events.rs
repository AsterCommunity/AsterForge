//! Every account event a flow audits, to read an audit row's action back
//! ([`super::World::audits`]).

use aster_forge_auth::accounts::lifecycle::{AccountEvent, AdminAction};

const EVENTS: [AccountEvent; 20] = [
    AccountEvent::ResetMailed,
    AccountEvent::ActivationMailed,
    AccountEvent::AddressTakenNoticed,
    AccountEvent::Activated,
    AccountEvent::ActivationFailed,
    AccountEvent::ActivationRefused,
    AccountEvent::PasswordReset,
    AccountEvent::CredentialsRemoved,
    AccountEvent::ResetRefused,
    AccountEvent::PasswordChanged,
    AccountEvent::AccessReviewFinished,
    AccountEvent::EmailChangeRequested,
    AccountEvent::EmailChangeCancelled,
    AccountEvent::EmailChanged,
    AccountEvent::EmailChangeRefused,
    AccountEvent::EmailCodeSent,
    AccountEvent::CreatedThroughProvider,
    AccountEvent::ProvenThroughProvider,
    AccountEvent::IdentityLinked,
    AccountEvent::CreatedThroughInvitation,
];

/// Every event, the administrative ones of each action included.
pub(super) fn every_event() -> impl Iterator<Item = AccountEvent> {
    EVENTS
        .into_iter()
        .chain(AdminAction::ALL.into_iter().flat_map(|action| {
            [
                AccountEvent::Administered(action),
                AccountEvent::AdministrationRefused(action),
            ]
        }))
}
