//! An administrator's batch of changes.

use super::super::audit::AccountEvent;
use super::super::effect::{AddressStanding, Sessions, Transition, Write};
use super::super::effect::{Audit, Decision, Effects, Hook, Links, Notice, Reason, Refusal};
use super::super::event::{AddressCheck, AdminBatch, AdminChange, NameClaim, Need, OtherWaysIn};
use super::super::state::{Live, Password, Standing, State};
use super::refused;
use crate::accounts::AccountStatus;

/// The order a batch is applied in, whatever order the product gave: the status and the
/// activation first (the checks of the later changes read the account as they leave it), then
/// the name, the address, the password, the second factors and the sessions.
pub(super) const fn rank(change: &AdminChange<'_>) -> u8 {
    match change {
        AdminChange::Status(_) => 0,
        AdminChange::Activate => 1,
        AdminChange::Rename(_) => 2,
        AdminChange::Email(_) => 3,
        AdminChange::TemporaryPassword(..) => 4,
        AdminChange::RequirePasswordChange => 5,
        AdminChange::RemoveSecondFactor => 6,
        AdminChange::EndSessions => 7,
    }
}

/// A batch that names one kind of change twice, or a temporary password together with
/// disabling (it is refused for a disabled account).
fn conflicting(changes: &[AdminChange<'_>]) -> bool {
    let twice = changes.iter().enumerate().any(|(index, change)| {
        changes[..index]
            .iter()
            .any(|earlier| rank(earlier) == rank(change))
    });
    let disables = changes
        .iter()
        .any(|change| matches!(change, AdminChange::Status(AccountStatus::Disabled)));
    let temporary = changes
        .iter()
        .any(|change| matches!(change, AdminChange::TemporaryPassword(..)));
    twice || (disables && temporary)
}

/// The notice a change mails with its audit.
const fn notice(change: &AdminChange<'_>) -> Option<Notice> {
    match change {
        AdminChange::TemporaryPassword(..) => Some(Notice::PasswordChanged),
        AdminChange::RemoveSecondFactor => Some(Notice::SecondFactorRemoved),
        AdminChange::Email(_) => Some(Notice::EmailChanged),
        _ => None,
    }
}

pub(super) fn administer<'a>(live: Live, batch: &AdminBatch<'a>) -> Decision<'a> {
    let changes = batch.changes;
    if conflicting(changes) {
        return refused(Reason::ConflictingChanges);
    }
    // The product decides each change first; one refusal refuses the batch, each refused change
    // audited.
    let mut declined = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        match batch.allowed[index] {
            None => return Decision::Need(Need::MayAdminister(index)),
            Some(false) => declined.push(Audit::of(AccountEvent::AdministrationRefused(
                change.action(),
            ))),
            Some(true) => {}
        }
    }
    if !declined.is_empty() {
        return Decision::Refused(Refusal {
            reason: Reason::ProductRefused,
            audits: declined,
        });
    }
    let mut ordered: Vec<usize> = (0..changes.len()).collect();
    ordered.sort_by_key(|&index| rank(&changes[index]));
    // Every check before any write, each on the account as the earlier changes leave it.
    let mut status = live.status;
    let mut pending = live.registration_pending();
    let mut awaiting = matches!(live.standing, Standing::AwaitingActivation(_));
    let mut written = Vec::with_capacity(ordered.len());
    for index in ordered {
        match &changes[index] {
            AdminChange::Status(to) => {
                if status == *to {
                    continue;
                }
                status = *to;
            }
            AdminChange::Activate => {
                if !awaiting {
                    continue;
                }
                awaiting = false;
                pending = false;
            }
            AdminChange::Rename(_) => {
                // A registration's name is held until its window ends; moving the hold would wait
                // on the removal's hold lock while holding the account (the removal locks them
                // the other way round).
                if pending {
                    return refused(Reason::AwaitsActivation);
                }
                match batch.claims[index] {
                    None => return Decision::Need(Need::ClaimName(index)),
                    Some(NameClaim::Same) => continue,
                    Some(NameClaim::Taken) => return refused(Reason::UsernameTaken),
                    Some(NameClaim::Free) => {}
                }
            }
            AdminChange::Email(_) => match batch.addresses[index] {
                None => return Decision::Need(Need::CheckAddress(index)),
                Some(AddressCheck::Same) => continue,
                Some(AddressCheck::Taken) => return refused(Reason::EmailTaken),
                Some(AddressCheck::Free) => {}
            },
            AdminChange::TemporaryPassword(..) => {
                if status == AccountStatus::Disabled {
                    return Decision::Refused(Refusal {
                        reason: Reason::NotForThisAccount,
                        audits: vec![Audit::of(AccountEvent::AdministrationRefused(
                            changes[index].action(),
                        ))],
                    });
                }
            }
            AdminChange::RequirePasswordChange
            | AdminChange::RemoveSecondFactor
            | AdminChange::EndSessions => {}
        }
        written.push(&changes[index]);
    }
    if written
        .iter()
        .any(|change| matches!(change, AdminChange::RemoveSecondFactor))
    {
        match batch.second_factors_removed {
            None => return Decision::Need(Need::RemoveSecondFactors),
            Some(false) => {
                written.retain(|change| !matches!(change, AdminChange::RemoveSecondFactor));
            }
            Some(true) => {}
        }
    }
    if written.is_empty() {
        return refused(Reason::NothingToDo);
    }
    Decision::Next(transition(live, &written))
}

/// The writes of `written`, in the lock order, then each one's notice and audit.
fn transition<'a>(live: Live, written: &[&AdminChange<'a>]) -> Transition<'a> {
    let mut state = live;
    let mut effects = Effects::default();
    for change in written {
        let write = match **change {
            AdminChange::RequirePasswordChange => {
                state.password = match state.password {
                    Password::None | Password::NoneMustChange => Password::NoneMustChange,
                    Password::Set | Password::Temporary => Password::Temporary,
                };
                Write::RequirePasswordChange { to: state.password }
            }
            AdminChange::TemporaryPassword(hash, _) => {
                state.password = Password::Temporary;
                Write::TemporaryPassword(hash.hash())
            }
            AdminChange::Status(to) => {
                state.status = to;
                Write::Status(to)
            }
            AdminChange::Activate => {
                state.standing = Standing::Assumed;
                Write::Activate
            }
            AdminChange::Rename(username) => Write::Rename(username),
            AdminChange::Email(address) => {
                // An administrator can waive the proof, not supply it; an account awaiting
                // activation keeps that standing (and its window).
                let standing = if matches!(state.standing, Standing::AwaitingActivation(_)) {
                    AddressStanding::KeepAwaiting
                } else {
                    state.standing = Standing::Assumed;
                    AddressStanding::Assumed
                };
                state.pending_email = false;
                Write::Email { address, standing }
            }
            AdminChange::EndSessions | AdminChange::RemoveSecondFactor => continue,
        };
        effects.writes.push(write);
    }
    effects.second_factors = written
        .iter()
        .any(|change| matches!(change, AdminChange::RemoveSecondFactor));
    if written
        .iter()
        .any(|change| !matches!(change, AdminChange::Activate | AdminChange::Rename(_)))
    {
        effects.sessions = Some(Sessions::Every);
    }
    if written.iter().any(|change| {
        matches!(
            change,
            AdminChange::TemporaryPassword(..)
                | AdminChange::Status(AccountStatus::Disabled)
                | AdminChange::Email(_)
        )
    }) {
        effects.links.push(Links::PasswordReset);
    }
    // A new address: the pending change was cleared with it, its link goes too.
    if written
        .iter()
        .any(|change| matches!(change, AdminChange::Email(_)))
    {
        effects.links.push(Links::EmailChange);
    }
    if written.iter().any(|change| {
        matches!(
            change,
            AdminChange::TemporaryPassword(_, OtherWaysIn::Remove)
        )
    }) {
        effects.hooks.push(Hook::RemoveCredentials);
    }
    effects.audits = written
        .iter()
        .map(|change| Audit {
            event: AccountEvent::Administered(change.action()),
            notice: notice(change),
        })
        .collect();
    Transition {
        state: State::Live(state),
        effects,
    }
}
