//! The rules every transition keeps, checked over every reachable state and event
//! ([`super::invariants_hold_for_every_state_and_event`]).
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

mod rules;
use rules::*;

pub(super) fn transition_invariants(
    state: State,
    event: &Event<'_>,
    transition: &Transition<'_>,
    context: &dyn Fn() -> String,
) {
    let effects = &transition.effects;
    // A delivery writes nothing: the allowance, the link and the mail are its own.
    if let Event::Deliver { .. } = event {
        return delivery_invariants(state, transition, context);
    }
    // Only a creation makes an account live from none, and a creation only that.
    match event {
        Event::Create { new, .. } => return creation_invariants(state, new, transition, context),
        Event::Register { .. } => {
            return registration_invariants(state, event, transition, context);
        }
        #[cfg(feature = "invitations")]
        Event::AcceptInvitation => return acceptance_invariants(state, transition, context),
        #[cfg(feature = "external")]
        Event::CreateThroughProvider { .. } => {
            return provider_creation_invariants(state, event, transition, context);
        }
        _ => {}
    }
    // No other event makes an account live from none, none makes a deleted one live, and only a
    // deletion makes a live one deleted.
    if !matches!(state, State::Live(_)) {
        assert!(!matches!(transition.state, State::Live(_)), "{}", context());
    }
    if matches!(transition.state, State::Deleted(_)) && matches!(state, State::Live(_)) {
        assert!(matches!(event, Event::Delete { .. }), "{}", context());
        assert!(matches!(effects.end, End::MarkDeleted(_)), "{}", context());
    }
    // Only an event the owner makes in a session carries that session over: the end of the
    // access review in the session the reset opened, and the owner's own new password; and it
    // always does, so its other sessions end. No other session finishes the review.
    assert_eq!(
        effects.sessions == Some(Sessions::CarryOver),
        matches!(
            event,
            Event::FinishAccessReview {
                session: SessionOrigin::PasswordReset
            } | Event::ChangeOwnPassword { .. }
        ),
        "{}",
        context()
    );
    // A session goes on only for an account that may sign in, before and after: the lock found
    // it live, and it must stay usable.
    if effects.sessions == Some(Sessions::CarryOver) {
        let (State::Live(before), State::Live(after)) = (state, transition.state) else {
            panic!("a carry-over keeps a live account: {}", context());
        };
        assert!(before.may_sign_in() && after.may_sign_in(), "{}", context());
    }
    spent_link_invariants(event, effects, context);
    // The end matches the state after it.
    match effects.end {
        End::MarkDeleted(name) => {
            assert_eq!(transition.state, State::Deleted(name), "{}", context());
        }
        End::Remove => assert_eq!(transition.state, State::Absent, "{}", context()),
        End::ReleaseName => assert_eq!(
            transition.state,
            State::Deleted(DeletedName::Released),
            "{}",
            context()
        ),
        End::Keep | End::ReleaseHold => {}
    }
    let (State::Live(before), State::Live(after)) = (state, transition.state) else {
        return;
    };
    activation_end_invariants(event, before, after, context);
    if checked_whole(event, before, after, effects, context) {
        return;
    }
    let changes = batch_of(event);
    let wrote = |pick: fn(&Write<'_>) -> bool| effects.writes.iter().any(pick);
    password_invariants(effects, context);
    // A stricter restriction, a disabled account or an administrator's new password: every
    // session ends.
    let stricter = restriction_rank(after.restriction()) > restriction_rank(before.restriction());
    let disabled =
        before.status == AccountStatus::Active && after.status == AccountStatus::Disabled;
    if stricter || disabled || wrote(|write| matches!(write, Write::TemporaryPassword(_))) {
        assert_eq!(effects.sessions, Some(Sessions::Every), "{}", context());
    }
    // A proof withdrawal ends every session: access built on the withdrawn proof stops, and the
    // outstanding reset and email-change links end with it (a live one would prove the address
    // again at a confirmation made after the withdrawal).
    unprove_invariants(effects, context);
    // Nothing here proves an address, unless the batch's administrator proved it.
    let proved = wrote(|write| matches!(write, Write::Prove));
    if after.standing == Standing::Proven && !proved {
        assert_eq!(before.standing, Standing::Proven, "{}", context());
    }
    // An account that may not sign in becomes one that may only through an administrator's
    // change of its status, activation or proof.
    if !before.may_sign_in() && after.may_sign_in() {
        assert!(
            changes.iter().any(|change| matches!(
                change,
                AdminChange::Activate
                    | AdminChange::Prove
                    | AdminChange::Status(AccountStatus::Active)
            )),
            "{}",
            context()
        );
    }
    batch_invariants(event, effects, context);
    review_invariants(before, after, event, effects, context);
    writes_invariants(before, after, effects, context);
}

/// A proof withdrawal ends every session: access built on the withdrawn proof stops, and the
/// outstanding reset and email-change links end with it (a live one would prove the address
/// again at a confirmation made after the withdrawal).
fn unprove_invariants(effects: &Effects<'_>, context: &dyn Fn() -> String) {
    if effects
        .writes
        .iter()
        .any(|write| matches!(write, Write::Unprove))
    {
        assert_eq!(effects.sessions, Some(Sessions::Every), "{}", context());
        assert!(
            effects.links.contains(&Links::Of(Purpose::PasswordReset)),
            "{}",
            context()
        );
        assert!(
            effects.links.contains(&Links::Of(Purpose::EmailChange)),
            "{}",
            context()
        );
    }
}

/// An account leaves the wait for its activation only by its activation link, a reset, or an
/// administrator's activation (47, #676 Q4): nothing else ends the wait and its window.
fn activation_end_invariants(
    event: &Event<'_>,
    before: Live,
    after: Live,
    context: &dyn Fn() -> String,
) {
    if matches!(before.standing, Standing::AwaitingActivation(_))
        && !matches!(after.standing, Standing::AwaitingActivation(_))
    {
        assert!(
            matches!(
                event,
                Event::ConfirmActivation { .. } | Event::ConfirmReset { .. }
            ) || batch_of(event)
                .iter()
                .any(|change| matches!(change, AdminChange::Activate | AdminChange::Prove)),
            "{}",
            context()
        );
    }
}

/// The events whose every effect one rule checks whole, from a live account to a live one: the
/// proofs of the address, a wrong activation password, the owner's email change and the events
/// a link brings. `true` when `event` is one (and its rule held).
fn checked_whole(
    event: &Event<'_>,
    before: Live,
    after: Live,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) -> bool {
    #[cfg(any(feature = "external", feature = "mfa"))]
    if let Some(proved) = proof_of(event) {
        proof_invariants(proved, before, after, effects, context);
        return true;
    }
    match event {
        Event::FailActivation { .. } => {
            failed_activation_invariants(event, before, after, effects, context);
        }
        Event::RequestEmailChange { .. }
        | Event::CancelEmailChange
        | Event::ConfirmEmailChange { .. } => {
            email_change_invariants(event, before, after, effects, context);
        }
        _ if link_event(event).is_some() => link_invariants(event, before, after, effects, context),
        _ => return false,
    }
    true
}

/// Only a reset, an activation or an email change's confirmation spends a link: the one it came
/// by.
fn spent_link_invariants(event: &Event<'_>, effects: &Effects<'_>, context: &dyn Fn() -> String) {
    assert_eq!(effects.spend_link, link_event(event), "{}", context());
}

/// A delivery goes to a live account its state takes (never one past its registration window,
/// whose removal waits), and changes nothing of it.
fn delivery_invariants(state: State, transition: &Transition<'_>, context: &dyn Fn() -> String) {
    let State::Live(live) = state else {
        panic!("a delivery goes to a live account: {}", context());
    };
    assert_ne!(
        live.standing,
        Standing::AwaitingActivation(Window::Ended),
        "{}",
        context()
    );
    assert_eq!(transition.state, state, "{}", context());
    assert_eq!(transition.effects, Effects::default(), "{}", context());
}

/// The owner's email change, whole.
///
/// A request's one effect is the pending address, which the request's flow applies at the stage
/// of the account's allowance, after taking it (`execute_at`, which refuses anything bound to
/// another stage), so nothing else may ride along. A cancellation drops the pending
/// address and its link. A confirmation spends its link; another account holding the address
/// meanwhile drops the pending address with the refusal audited, else the address changes,
/// proven, with the allowance cleared and the former address told. No session, second factor,
/// other link or hook moves, and nothing but the email change itself.
fn email_change_invariants(
    event: &Event<'_>,
    before: Live,
    after: Live,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    // In a session: only an account that may sign in has one.
    assert!(before.may_sign_in(), "{}", context());
    let (expected_after, expected_effects) = match *event {
        Event::RequestEmailChange {
            address,
            own,
            binding,
            admitted,
        } => {
            // The own address, proven already, is nothing to ask for; a resend whose stored
            // link no longer binds the address the account has has nothing to mail again. Else
            // only what the product admits. Applied after the allowance, at that stage
            // (`execute_at`).
            assert!(!own || before.standing != Standing::Proven, "{}", context());
            assert_ne!(binding, Some(LinkBinding::Moved), "{}", context());
            assert_eq!(admitted, Some(Permission::Allowed), "{}", context());
            assert!(effects.stay_at_stage(), "{}", context());
            (
                Live {
                    email_change: EmailChange::Pending,
                    ..before
                },
                Effects {
                    writes: vec![Write::PendingEmail(Some(address))],
                    ..Effects::default()
                },
            )
        }
        Event::CancelEmailChange => {
            assert_eq!(before.email_change, EmailChange::Pending, "{}", context());
            (
                Live {
                    email_change: EmailChange::None,
                    ..before
                },
                Effects {
                    writes: vec![Write::PendingEmail(None)],
                    links: vec![Links::Of(Purpose::EmailChange)],
                    audits: vec![Audit::of(AccountEvent::EmailChangeCancelled)],
                    ..Effects::default()
                },
            )
        }
        Event::ConfirmEmailChange {
            link,
            address,
            admitted,
            check,
        } => {
            assert_eq!(before.email_change, EmailChange::Pending, "{}", context());
            assert_eq!(admitted, Some(Permission::Allowed), "{}", context());
            let Some(address) = address else {
                panic!("a confirmation names the pending address: {}", context());
            };
            confirmed(before, link, address, check)
        }
        _ => unreachable!("not an email change: {}", context()),
    };
    assert_eq!(after, expected_after, "{}", context());
    assert_eq!(*effects, expected_effects, "{}", context());
}

/// What a confirmation of the pending `address` by `link` does to `before`, the address checked
/// as `check`: taken meanwhile, the account's own (proven, unchanged, no notice: #865), or free.
fn confirmed<'a>(
    before: Live,
    link: MailedLink<'a>,
    address: &'a NormalizedEmail,
    check: Option<AddressCheck>,
) -> (Live, Effects<'a>) {
    if check == Some(AddressCheck::Taken) {
        (
            Live {
                email_change: EmailChange::None,
                ..before
            },
            Effects {
                writes: vec![Write::PendingEmail(None)],
                spend_link: Some(link),
                audits: vec![Audit::of(AccountEvent::EmailChangeRefused)],
                ..Effects::default()
            },
        )
    } else if check == Some(AddressCheck::Same) {
        // The own address: proven, unchanged, and nobody is told of a change (#865).
        (
            Live {
                standing: Standing::Proven,
                email_change: EmailChange::None,
                ..before
            },
            Effects {
                writes: vec![Write::PendingEmail(None), Write::Prove],
                allowances: Allowances::Clear(Purpose::EmailChange),
                spend_link: Some(link),
                audits: vec![Audit::of(AccountEvent::ProvenByEmailChange)],
                ..Effects::default()
            },
        )
    } else {
        (
            Live {
                standing: Standing::Proven,
                email_change: EmailChange::None,
                ..before
            },
            Effects {
                writes: vec![Write::Email {
                    address,
                    standing: AddressStanding::Proven,
                }],
                allowances: Allowances::Clear(Purpose::EmailChange),
                spend_link: Some(link),
                audits: vec![Audit {
                    event: AccountEvent::EmailChanged,
                    notice: Some(Notice::EmailChanged),
                }],
                ..Effects::default()
            },
        )
    }
}

/// The audit of a proof of the address by `event` (a provider's claims, an email code); `None`
/// for any other event.
#[cfg(any(feature = "external", feature = "mfa"))]
fn proof_of(event: &Event<'_>) -> Option<AccountEvent> {
    match event {
        #[cfg(feature = "external")]
        Event::ProveThroughProvider => Some(AccountEvent::ProvenThroughProvider),
        #[cfg(feature = "mfa")]
        Event::ProveByEmailCode => Some(AccountEvent::ProvenByEmailCode),
        _ => None,
    }
}

/// A proof by a provider's claims proves an unchecked or assumed address, never one awaiting
/// activation; one by an email code only an assumed one (the codes go to no other unproven
/// address). Then the address is proven,
/// nothing else changes, and the proof is audited; every effect stays at the stage the flow
/// holds the account at (`execute_at`, the email-code step).
#[cfg(any(feature = "external", feature = "mfa"))]
fn proof_invariants(
    proved: AccountEvent,
    before: Live,
    after: Live,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    #[cfg(feature = "mfa")]
    if proved == AccountEvent::ProvenByEmailCode {
        assert_eq!(before.standing, Standing::Assumed, "{}", context());
    }
    assert!(
        matches!(before.standing, Standing::Unchecked | Standing::Assumed),
        "{}",
        context()
    );
    assert_eq!(
        after,
        Live {
            standing: Standing::Proven,
            ..before
        },
        "{}",
        context()
    );
    assert_eq!(
        *effects,
        Effects {
            writes: vec![Write::Prove],
            audits: vec![Audit::of(proved)],
            ..Effects::default()
        },
        "{}",
        context()
    );
    assert!(effects.stay_at_stage(), "{}", context());
}

/// An external provider's creation: from no account only, password sign-in on or off alike (the
/// event has no such fact), to an active account without a password, proven when the provider is
/// authoritative for the address and assumed otherwise, nothing pending; the insert (assumed, as
/// every insert), the proof for a proven one, the product's profile row with the provider's
/// display name, the creation's audit; after the insert, every effect stays at the account stage
/// (`execute_at`).
#[cfg(feature = "external")]
fn provider_creation_invariants(
    state: State,
    event: &Event<'_>,
    transition: &Transition<'_>,
    context: &dyn Fn() -> String,
) {
    let Event::CreateThroughProvider {
        authoritative,
        display_name,
        password_change,
    } = *event
    else {
        unreachable!("not a provider's creation: {}", context());
    };
    assert_eq!(state, State::Absent, "{}", context());
    let standing = if authoritative {
        Standing::Proven
    } else {
        Standing::Assumed
    };
    let expected_password = Password::None.with_change(password_change);
    assert_eq!(
        transition.state,
        State::Live(Live {
            status: AccountStatus::Active,
            standing,
            password: expected_password,
            email_change: EmailChange::None,
            access_review: AccessReview::Done,
        }),
        "{}",
        context()
    );
    let mut writes = vec![Write::Create {
        standing: Standing::Assumed,
        must_change_password: password_change == PasswordChangeDue::Required,
        status: AccountStatus::Active,
    }];
    if authoritative {
        writes.push(Write::Prove);
    }
    assert_eq!(
        transition.effects,
        Effects {
            writes,
            hooks: vec![Hook::AccountCreated { display_name }],
            audits: vec![Audit::of(AccountEvent::CreatedThroughProvider)],
            ..Effects::default()
        },
        "{}",
        context()
    );
    let mut rest = transition.effects.clone();
    rest.writes.remove(0);
    assert!(rest.stay_at_stage(), "{}", context());
}

/// A wrong password on an activation link is recorded only while the account would take that
/// activation (a confirmation's rule: active, awaiting it with no window or one still running,
/// the link to its own address), and nothing but the record is written.
fn failed_activation_invariants(
    event: &Event<'_>,
    before: Live,
    after: Live,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    assert!(
        matches!(
            event,
            Event::FailActivation {
                address_matches: true
            }
        ),
        "{}",
        context()
    );
    assert_eq!(before.status, AccountStatus::Active, "{}", context());
    assert!(
        matches!(
            before.standing,
            Standing::AwaitingActivation(Window::Open | Window::None)
        ),
        "{}",
        context()
    );
    assert_eq!(after, before, "{}", context());
    assert_eq!(
        *effects,
        Effects {
            audits: vec![Audit::of(AccountEvent::ActivationFailed)],
            ..Effects::default()
        },
        "{}",
        context()
    );
}

/// An event that comes by a mailed link: a reset or an activation.
fn link_invariants(
    event: &Event<'_>,
    before: Live,
    after: Live,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    if let Event::ConfirmReset { .. } = event {
        reset_invariants(before, after, effects, context);
    } else {
        activation_invariants(before, after, effects, context);
    }
}

/// An activation by a mailed link: only of an active account awaiting it with no window or one
/// still running (never after the window ended, 47 #676 Q4), which then may sign in with its
/// address proven and nothing else changed; the activation allowance is cleared, and only the
/// activation is audited.
fn activation_invariants(
    before: Live,
    after: Live,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    assert_eq!(before.status, AccountStatus::Active, "{}", context());
    assert!(
        matches!(
            before.standing,
            Standing::AwaitingActivation(Window::Open | Window::None)
        ),
        "{}",
        context()
    );
    assert_eq!(
        after,
        Live {
            standing: Standing::Proven,
            ..before
        },
        "{}",
        context()
    );
    assert!(after.may_sign_in(), "{}", context());
    assert_eq!(
        *effects,
        Effects {
            writes: vec![Write::Prove],
            allowances: Allowances::Clear(Purpose::Activation),
            spend_link: effects.spend_link,
            audits: vec![Audit::of(AccountEvent::Activated)],
            ..Effects::default()
        },
        "{}",
        context()
    );
}

/// A reset by a mailed link (design §3.3): only of an active account inside any registration
/// window, which may then sign in, with the password set, nothing pending, the address proven
/// and the access review due, whatever it was; every session ends, the reset allowance is
/// cleared, every link and code of the account ends, the account's credentials go when the
/// address was unproven, the product's pending changes always, and the owner hears of it once.
fn reset_invariants(
    before: Live,
    after: Live,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    assert_eq!(before.status, AccountStatus::Active, "{}", context());
    assert_ne!(
        before.standing,
        Standing::AwaitingActivation(Window::Ended),
        "{}",
        context()
    );
    assert_eq!(
        after,
        Live {
            standing: Standing::Proven,
            password: Password::Set,
            email_change: EmailChange::None,
            access_review: AccessReview::Due,
            ..before
        },
        "{}",
        context()
    );
    assert!(after.may_sign_in(), "{}", context());
    let removed = !matches!(before.standing, Standing::Proven | Standing::Assumed);
    let mut hooks = Vec::new();
    let mut audits = vec![Audit {
        event: AccountEvent::PasswordReset,
        notice: Some(Notice::PasswordChanged),
    }];
    if removed {
        hooks.push(Hook::RemoveCredentials);
        audits.push(Audit::of(AccountEvent::CredentialsRemoved));
    }
    hooks.push(Hook::AccountRecovered(if removed {
        ResetCredentials::Removed
    } else {
        ResetCredentials::Kept
    }));
    assert!(
        matches!(effects.writes.as_slice(), [Write::Reset(_)]),
        "{}",
        context()
    );
    assert_eq!(effects.sessions, Some(Sessions::Every), "{}", context());
    assert_eq!(effects.second_factors, FactorRemoval::Keep, "{}", context());
    #[cfg(feature = "legacy-recovery-codes")]
    assert_eq!(
        effects.legacy_recovery_codes,
        LegacyRecoveryCodesRemoval::Keep,
        "a password reset keeps the second factors, legacy codes included: {}",
        context()
    );
    assert_eq!(
        effects.allowances,
        Allowances::Clear(Purpose::PasswordReset),
        "{}",
        context()
    );
    assert_eq!(effects.links, [Links::All], "{}", context());
    assert_eq!(effects.hooks, hooks, "{}", context());
    assert_eq!(effects.audits, audits, "{}", context());
    assert_eq!(effects.end, End::Keep, "{}", context());
}
