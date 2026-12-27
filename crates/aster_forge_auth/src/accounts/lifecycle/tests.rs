//! The lifecycle over every state and every event: invariants that hold for each pair (not a
//! second copy of the table), and the documentation's table, rendered from [`next`].
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

mod batches;
mod happens;
mod invariants;
#[cfg(all(feature = "invitations", feature = "external", feature = "mfa"))]
mod table;

use std::sync::Arc;

use aster_forge_cache::{CacheMetrics, MemoryCache};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
};
use aster_forge_utils::time::SystemClock;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::{Username, UsernamePolicy};

use super::*;
use crate::accounts::{AccountStatus, NewAccount};
use crate::credentials::{
    CredentialVerifier, LoginBackoff, NewPasswordHash, PasswordHashConcurrency, PasswordHashRuntime,
};
use crate::tokens::Restriction;
use crate::verification::FoundLink;

/// Every state.
fn states() -> Vec<State> {
    let mut states = vec![
        State::Absent,
        State::Deleted(DeletedName::Reserved),
        State::Deleted(DeletedName::Released),
    ];
    for status in [AccountStatus::Active, AccountStatus::Disabled] {
        for standing in [
            Standing::AwaitingActivation(Window::Open),
            Standing::AwaitingActivation(Window::Ended),
            Standing::AwaitingActivation(Window::None),
            Standing::Unchecked,
            Standing::Assumed,
            Standing::Proven,
        ] {
            for password in [
                Password::None,
                Password::Set,
                Password::Temporary,
                Password::NoneMustChange,
            ] {
                for email_change in [EmailChange::None, EmailChange::Pending] {
                    for access_review in [AccessReview::Done, AccessReview::Due] {
                        states.push(State::Live(Live {
                            status,
                            standing,
                            password,
                            email_change,
                            access_review,
                        }));
                    }
                }
            }
        }
    }
    states
}

/// What the events borrow.
struct Inputs {
    hash: NewPasswordHash,
    username: Username,
    address: NormalizedEmail,
    /// A new account's password.
    password: crate::credentials::NewPasswordHash,
    /// The reset link a reset comes by.
    link: FoundLink,
}

async fn inputs() -> Inputs {
    let hasher = PasswordHashRuntime::with_policy(
        PasswordHashConcurrency::new::<1>(),
        PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(8, 1, 1, 32).expect("work factor"),
            PasswordHashVerificationLimits::new(64, 1, 1, 32).expect("limits"),
        )
        .expect("policy"),
    );
    let backoff = LoginBackoff::new(
        Arc::new(MemoryCache::new(60, CacheMetrics::disabled())),
        aster_forge_cache::GcraLimiter::new(
            std::sync::Arc::new(aster_forge_cache::MemoryCache::new(
                60,
                aster_forge_cache::CacheMetrics::disabled(),
            )),
            aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap(),
        aster_forge_utils::reverse_dns::ReverseDns::new("com.example.test.login"),
        crate::credentials::LoginBackoffPolicy::new(
            crate::credentials::DEFAULT_LOGIN_BACKOFF_THRESHOLD,
            crate::credentials::DEFAULT_LOGIN_BACKOFF_WINDOW,
            crate::credentials::DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
            crate::credentials::DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
            crate::credentials::AttemptBucket {
                limit: aster_forge_cache::GcraLimitConfig::new(
                    std::num::NonZeroU64::MIN,
                    std::num::NonZeroU32::new(1000).unwrap(),
                )
                .unwrap(),
                fallback: aster_forge_cache::GcraFallback::Local,
            },
        )
        .unwrap(),
        Arc::new(SystemClock),
    );
    let password = crate::credentials::NewPasswordHash(
        hasher.hash_password("a new one").await.expect("hashed"),
    );
    let verifier = CredentialVerifier::new(hasher, backoff, UsernamePolicy::ASCII_4_TO_16)
        .await
        .expect("verifier");
    Inputs {
        hash: verifier
            .hash_new_password("a temporary one")
            .await
            .expect("hashed"),
        link: crate::verification::store::fixtures::found_link(),
        username: UsernamePolicy::ASCII_4_TO_16
            .parse("renamed")
            .expect("a username"),
        address: NormalizedEmail::parse("new@example.test").expect("an address"),
        password,
    }
}

/// Every creation: each status, with and without a password change due.
fn creations(inputs: &Inputs) -> Vec<NewAccount<'_>> {
    let mut creations = Vec::new();
    for status in [AccountStatus::Active, AccountStatus::Disabled] {
        for must_change_password in [false, true] {
            creations.push(NewAccount {
                username: &inputs.username,
                email: &inputs.address,
                password: &inputs.password,
                must_change_password,
                status,
            });
        }
    }
    creations
}

/// Every administrative change.
fn changes(inputs: &Inputs) -> Vec<AdminChange<'_>> {
    vec![
        AdminChange::PasswordChange(PasswordChangeDue::Required),
        AdminChange::PasswordChange(PasswordChangeDue::Waived),
        AdminChange::TemporaryPassword(&inputs.hash, OtherWaysIn::Keep),
        AdminChange::TemporaryPassword(&inputs.hash, OtherWaysIn::Remove),
        AdminChange::Status(AccountStatus::Active),
        AdminChange::Status(AccountStatus::Disabled),
        AdminChange::EndSessions,
        AdminChange::Activate,
        AdminChange::Prove,
        AdminChange::Unprove,
        AdminChange::RemoveSecondFactor,
        AdminChange::Rename(&inputs.username),
        AdminChange::Email(&inputs.address),
    ]
}

/// Every batch of one or two changes, in both orders.
/// Every batch of one, two or three distinct changes, in every order a product may give them
/// (a batch that names one kind twice, `Status` both ways say, is among them: refused).
fn batches<'a>(changes: &'a [AdminChange<'a>]) -> Vec<Vec<AdminChange<'a>>> {
    let mut batches = Vec::new();
    for first in 0..changes.len() {
        batches.push(vec![changes[first]]);
        for second in (0..changes.len()).filter(|&i| i != first) {
            batches.push(vec![changes[first], changes[second]]);
            for third in (0..changes.len()).filter(|&i| i != first && i != second) {
                batches.push(vec![changes[first], changes[second], changes[third]]);
            }
        }
    }
    batches
}

/// Every event without a batch or a creation, each fact unknown.
fn events(inputs: &Inputs) -> Vec<Event<'_>> {
    let mut events = vec![
        Event::ChangeOwnPassword {
            password: &inputs.hash,
        },
        Event::FinishAccessReview {
            session: SessionOrigin::PasswordReset,
        },
        Event::FinishAccessReview {
            session: SessionOrigin::SignIn,
        },
        Event::SignIn {
            origin: SessionOrigin::PasswordReset,
        },
        Event::SignIn {
            origin: SessionOrigin::SignIn,
        },
        Event::ReleaseName { allowed: None },
        #[cfg(feature = "invitations")]
        Event::AcceptInvitation,
        #[cfg(feature = "external")]
        Event::ProveThroughProvider,
        #[cfg(feature = "mfa")]
        Event::ProveByEmailCode,
    ];
    #[cfg(feature = "external")]
    for (authoritative, display_name) in [(true, Some("A Display Name")), (false, None)] {
        for password_change in [PasswordChangeDue::Waived, PasswordChangeDue::Required] {
            events.push(Event::CreateThroughProvider {
                authoritative,
                display_name,
                password_change,
            });
        }
    }
    for address_matches in [false, true] {
        for password_sign_in in [false, true] {
            events.push(Event::ConfirmReset {
                link: MailedLink(&inputs.link),
                password: Some(&inputs.hash),
                address_matches,
                password_sign_in,
                admitted: None,
            });
        }
    }
    for address_matches in [false, true] {
        for version_matches in [false, true] {
            events.push(Event::ConfirmActivation {
                link: MailedLink(&inputs.link),
                address_matches,
                version_matches,
                admitted: None,
            });
        }
    }
    events.extend(owner_events(inputs));
    for awaits_activation in [false, true] {
        for password_sign_in in [false, true] {
            events.push(Event::Register {
                awaits_activation,
                password_sign_in,
            });
        }
    }
    for delivery in [
        Delivery::PasswordReset,
        Delivery::Activation,
        Delivery::AddressTaken,
    ] {
        events.push(Event::Deliver {
            delivery,
            admitted: None,
        });
    }
    for name in [NameAfterDeletion::Reserve, NameAfterDeletion::Release] {
        events.push(Event::Delete {
            name,
            allowed: None,
        });
    }
    for holder in [Holder::None, Holder::Named, Holder::Renamed] {
        events.push(Event::RemoveUnactivated {
            holder,
            remove: None,
        });
    }
    events
}

/// The owner's email change and a wrong activation password, each way their facts go.
fn owner_events(inputs: &Inputs) -> Vec<Event<'_>> {
    let mut events = Vec::new();
    events.push(Event::CancelEmailChange);
    for address_matches in [false, true] {
        events.push(Event::FailActivation { address_matches });
    }
    for own in [false, true] {
        for binding in [None, Some(LinkBinding::Current), Some(LinkBinding::Moved)] {
            events.push(Event::RequestEmailChange {
                address: &inputs.address,
                own,
                binding,
                admitted: None,
            });
        }
    }
    for address in [None, Some(&inputs.address)] {
        events.push(Event::ConfirmEmailChange {
            link: MailedLink(&inputs.link),
            address,
            admitted: None,
            check: None,
        });
    }
    events
}

/// `event` with what [`next`] asks of it in `state` answered each way it can be.
fn answered<'a>(state: State, event: &Event<'a>) -> Vec<Event<'a>> {
    // After one refusal the batch is refused whatever the product says of the rest: explore
    // the later answers only while every earlier one allowed (the product is asked in order).
    let declined_before = match event {
        Event::Administer(batch) => batch
            .facts
            .iter()
            .any(|facts| facts.allowed == Some(Permission::Refused)),
        _ => false,
    };
    let administer: &[Permission] = if declined_before {
        &[Permission::Allowed]
    } else {
        &[Permission::Refused, Permission::Allowed]
    };
    let mut out = Vec::new();
    for choice in 0.. {
        let mut answered = event.clone();
        let Decision::Need(need) = next(state, &mut answered) else {
            panic!("{state:?}: {event:?} asked, then didn't");
        };
        if !answer(need, choice, administer) {
            break;
        }
        out.push(answered);
    }
    out
}

/// Answers `need` with its `choice`-th value (`administer`: the product's answers to explore for
/// an administrator's change); `false` when it has fewer.
fn answer(need: Need<'_, '_>, choice: usize, administer: &[Permission]) -> bool {
    fn pick<T: Copy>(ask: Ask<'_, T>, values: &[T], choice: usize) -> bool {
        let Some(&value) = values.get(choice) else {
            return false;
        };
        ask.answer(value);
        true
    }
    let permissions = [Permission::Refused, Permission::Allowed];
    match need {
        Need::MayAdminister { ask, .. } => pick(ask, administer, choice),
        Need::MayCreate(ask)
        | Need::MayDelete(ask)
        | Need::MayReleaseName(ask)
        | Need::Admits(ask)
        | Need::AdmitsNewAddress { ask, .. } => pick(ask, &permissions, choice),
        Need::ClaimName { ask, .. } => pick(
            ask,
            &[NameClaim::Same, NameClaim::Taken, NameClaim::Free],
            choice,
        ),
        Need::CheckAddress { ask, .. } => pick(
            ask,
            &[AddressCheck::Same, AddressCheck::Taken, AddressCheck::Free],
            choice,
        ),
        Need::RemoveSecondFactors(ask) => pick(
            ask,
            &[
                SecondFactorsRemoval::NoneFound,
                SecondFactorsRemoval::Removed,
            ],
            choice,
        ),
        // Every explored reset carries its hash: `a_dead_link_refuses_before_any_hash` asks.
        Need::NewPasswordHash(_) => panic!("an explored reset without its hash"),
        Need::RemoveUnactivated(ask) => pick(
            ask,
            &[ExpiredRegistration::Keep, ExpiredRegistration::Remove],
            choice,
        ),
    }
}

/// Calls `visit` with every decision `event` can reach from `state`, each need answered every
/// way, and the fully answered event that reached it.
fn decide<'a>(
    state: State,
    event: Event<'a>,
    visit: &mut impl FnMut(&Event<'a>, &Decision<'_, 'a>),
) {
    let mut open = vec![(event, 0_usize)];
    while let Some((event, depth)) = open.pop() {
        assert!(depth < 64, "{state:?}: {event:?} never decides");
        let mut deciding = event.clone();
        match next(state, &mut deciding) {
            Decision::Need(_) => {
                open.extend(
                    answered(state, &event)
                        .into_iter()
                        .map(|answered| (answered, depth + 1)),
                );
            }
            decision => visit(&event, &decision),
        }
    }
}

/// Calls `visit` with every reachable (state, fully answered event, decision); returns how
/// many.
fn every(
    changes: &[AdminChange<'_>],
    creations: &[NewAccount<'_>],
    inputs: &Inputs,
    mut visit: impl FnMut(State, &Event<'_>, &Decision<'_, '_>),
) -> usize {
    let batches = batches(changes);
    let mut count = 0;
    for state in states() {
        let events = events(inputs)
            .into_iter()
            .chain(
                creations
                    .iter()
                    .map(|new| Event::Create { new, allowed: None }),
            )
            .chain(
                batches
                    .iter()
                    .map(|batch| Event::Administer(AdminBatch::new(batch))),
            );
        for event in events {
            decide(state, event, &mut |event, decision| {
                count += 1;
                visit(state, event, decision);
            });
        }
    }
    count
}

/// The administrative actions `event` names.
fn actions_of(event: &Event<'_>) -> Vec<AdminAction> {
    match event {
        Event::Administer(batch) => batch.changes().iter().map(AdminChange::action).collect(),
        Event::Create { .. } => vec![AdminAction::Create],
        Event::Delete { .. } => vec![AdminAction::Delete],
        Event::ReleaseName { .. } => vec![AdminAction::ReleaseName],
        Event::RemoveUnactivated { .. }
        | Event::FinishAccessReview { .. }
        | Event::SignIn { .. }
        | Event::ChangeOwnPassword { .. }
        | Event::ConfirmReset { .. }
        | Event::ConfirmActivation { .. }
        | Event::FailActivation { .. }
        | Event::Deliver { .. }
        | Event::Register { .. }
        | Event::RequestEmailChange { .. }
        | Event::CancelEmailChange
        | Event::ConfirmEmailChange { .. } => Vec::new(),
        #[cfg(feature = "invitations")]
        Event::AcceptInvitation => Vec::new(),
        #[cfg(feature = "external")]
        Event::CreateThroughProvider { .. } | Event::ProveThroughProvider => Vec::new(),
        #[cfg(feature = "mfa")]
        Event::ProveByEmailCode => Vec::new(),
    }
}

/// The link `event` came by: a reset's, an activation's or an email change's.
fn link_event<'a>(event: &Event<'a>) -> Option<MailedLink<'a>> {
    match event {
        Event::ConfirmReset { link, .. }
        | Event::ConfirmActivation { link, .. }
        | Event::ConfirmEmailChange { link, .. } => Some(*link),
        _ => None,
    }
}

/// The audits a refusal of an owner's event writes: a reset's, an activation's or an email
/// change's own refusal, once, when there is an account (a request for the own proven address,
/// or a cancellation with nothing pending, writes none); `None` for the other events.
fn refusal_audits(state: State, event: &Event<'_>, reason: Reason) -> Option<Vec<Audit>> {
    let refused = match event {
        Event::ConfirmReset { .. } => AccountEvent::ResetRefused,
        Event::ConfirmActivation { .. } => AccountEvent::ActivationRefused,
        Event::RequestEmailChange { .. } | Event::ConfirmEmailChange { .. }
            if !matches!(
                reason,
                Reason::NothingToDo | Reason::NothingToMail | Reason::MayNotSignIn
            ) =>
        {
            AccountEvent::EmailChangeRefused
        }
        Event::ConfirmEmailChange { .. } => return Some(Vec::new()),
        Event::RequestEmailChange { .. }
        | Event::CancelEmailChange
        | Event::FailActivation { .. } => return Some(Vec::new()),
        #[cfg(feature = "external")]
        Event::CreateThroughProvider { .. } | Event::ProveThroughProvider => {
            return Some(Vec::new());
        }
        #[cfg(feature = "mfa")]
        Event::ProveByEmailCode => return Some(Vec::new()),
        _ => return None,
    };
    Some(if matches!(state, State::Live(_)) {
        vec![Audit::of(refused)]
    } else {
        Vec::new()
    })
}

fn batch_of<'e, 'a>(event: &'e Event<'a>) -> &'e [AdminChange<'a>] {
    match event {
        Event::Administer(batch) => batch.changes(),
        _ => &[],
    }
}

fn restriction_rank(restriction: Restriction) -> u8 {
    match restriction {
        Restriction::None => 0,
        Restriction::ReviewAccess => 1,
        Restriction::MustChangePassword => 2,
    }
}

#[tokio::test]
async fn invariants_hold_for_every_state_and_event() {
    let inputs = inputs().await;
    let changes = changes(&inputs);
    let creations = creations(&inputs);
    let count = every(&changes, &creations, &inputs, |state, event, decision| {
        let context = || format!("{state:?} / {event:?}");
        match decision {
            Decision::Refused(refusal)
                if refusal_audits(state, event, refusal.reason).is_some() =>
            {
                assert_eq!(
                    Some(refusal.audits.clone()),
                    refusal_audits(state, event, refusal.reason),
                    "{}",
                    context()
                );
            }
            Decision::Refused(refusal) => {
                // A refusal mails nothing, and audits only refusals of the batch's own
                // changes, at most one each; nothing it audits was written.
                let actions = actions_of(event);
                let mut seen = Vec::new();
                for audit in &refusal.audits {
                    let AccountEvent::AdministrationRefused(action) = audit.event else {
                        panic!("a refusal audits only refusals: {}", context());
                    };
                    assert!(actions.contains(&action), "{}", context());
                    assert!(!seen.contains(&action), "{}", context());
                    seen.push(action);
                    assert_eq!(audit.notice, None, "{}", context());
                }
            }
            Decision::Next(transition) => {
                invariants::transition_invariants(state, event, transition, &context);
                purge_invariants(&transition.effects, &context);
            }
            Decision::Need(_) => panic!("answered: {}", context()),
        }
    });
    assert!(count > 500_000, "the space is explored: {count}");
}

/// The purge is queued exactly by a deletion: every live account a deletion marks deleted has
/// its content purged, and nothing else queues one.
fn purge_invariants(effects: &Effects<'_>, context: &dyn Fn() -> String) {
    assert_eq!(
        effects.purge == Purge::Queue,
        matches!(effects.end, End::MarkDeleted(_)),
        "{}",
        context()
    );
}

/// The check before the lock is the locked rule: where the preview of the unanswered event (a
/// reset before its hash, a queued mail before the product's admission) refuses, every answer of
/// what the locked decision asks refuses too; where it passes, some answer lets the event happen.
#[tokio::test]
async fn the_check_before_the_lock_is_the_locked_rule() {
    let inputs = inputs().await;
    let mut pairs = Vec::new();
    for address_matches in [false, true] {
        for password_sign_in in [false, true] {
            let reset = |password| Event::ConfirmReset {
                link: MailedLink(&inputs.link),
                password,
                address_matches,
                password_sign_in,
                admitted: None,
            };
            pairs.push((reset(None), reset(Some(&inputs.hash))));
        }
    }
    for delivery in [
        Delivery::PasswordReset,
        Delivery::Activation,
        Delivery::AddressTaken,
    ] {
        let deliver = Event::Deliver {
            delivery,
            admitted: None,
        };
        pairs.push((deliver.clone(), deliver));
    }
    for state in states() {
        for (before_the_lock, locked) in &pairs {
            let mut happens = false;
            decide(state, locked.clone(), &mut |_, decision| {
                happens |= matches!(decision, Decision::Next(_));
            });
            assert_eq!(
                preview(state, before_the_lock),
                happens,
                "{state:?} / {before_the_lock:?}"
            );
        }
    }
}

/// A reset without its hash asks for it exactly when nothing else refuses it, and is refused
/// otherwise: a dead link refuses before any hash, and the check before the lock (which stops at
/// the question) is the locked rule.
#[tokio::test]
async fn a_dead_link_refuses_before_any_hash() {
    let inputs = inputs().await;
    for state in states() {
        for address_matches in [false, true] {
            for password_sign_in in [false, true] {
                let mut event = Event::ConfirmReset {
                    link: MailedLink(&inputs.link),
                    password: None,
                    address_matches,
                    password_sign_in,
                    admitted: None,
                };
                let takes = match state {
                    State::Live(live) => {
                        live.status == AccountStatus::Active
                            && live.standing != Standing::AwaitingActivation(Window::Ended)
                            && address_matches
                            && password_sign_in
                    }
                    State::Absent | State::Deleted(_) => false,
                };
                let context = format!("{state:?} / {event:?}");
                assert_eq!(preview(state, &event), takes, "{context}");
                match next(state, &mut event) {
                    Decision::Need(Need::NewPasswordHash(_)) => assert!(takes, "{context}"),
                    Decision::Refused(_) => assert!(!takes, "{context}"),
                    decision => panic!("{context}: {decision:?}"),
                }
            }
        }
    }
}

/// A change slipped into a transition's effects.
type Slip = fn(&mut Effects<'_>);

/// `Effects::stay_at_stage`, the one check `execute_at` (and the email-code step) makes before
/// writing anything, refuses every effect bound to another stage than the held account's: each
/// one slipped into a transition `execute_at` applies is refused, and the product's own hooks
/// pass.
#[tokio::test]
async fn stay_at_stage_refuses_every_stage_bound_effect() {
    let inputs = inputs().await;
    let live = Live {
        status: AccountStatus::Active,
        standing: Standing::Assumed,
        password: Password::Set,
        email_change: EmailChange::None,
        access_review: AccessReview::Done,
    };
    let mut event = Event::RequestEmailChange {
        address: &inputs.address,
        own: false,
        binding: None,
        admitted: Some(Permission::Allowed),
    };
    let Decision::Next(transition) = next(State::Live(live), &mut event) else {
        panic!("an admitted request is decided");
    };
    let applied = transition.effects;
    assert!(applied.stay_at_stage());
    #[cfg_attr(
        not(feature = "legacy-recovery-codes"),
        expect(
            unused_mut,
            reason = "the legacy-recovery-codes build pushes its entry"
        )
    )]
    let mut slipped: Vec<(&str, Slip)> = vec![
        ("an insert", |effects| {
            effects.writes.insert(
                0,
                Write::Create {
                    standing: Standing::Assumed,
                    must_change_password: false,
                    status: AccountStatus::Active,
                },
            );
        }),
        ("the sessions", |effects| {
            effects.sessions = Some(Sessions::Every);
        }),
        ("the second factors", |effects| {
            effects.second_factors = FactorRemoval::Remove;
        }),
        ("an allowance", |effects| {
            effects.allowances = Allowances::Clear(Purpose::EmailChange);
        }),
        ("a link", |effects| effects.links.push(Links::All)),
        ("the external identities", |effects| {
            effects.hooks.push(Hook::RemoveCredentials);
        }),
        ("the purge", |effects| effects.purge = Purge::Queue),
        ("a notice", |effects| {
            effects.audits.push(Audit {
                event: AccountEvent::EmailChanged,
                notice: Some(Notice::EmailChanged),
            });
        }),
        ("the end of the row", |effects| effects.end = End::Remove),
    ];
    #[cfg(feature = "legacy-recovery-codes")]
    slipped.push(("the legacy recovery codes", |effects| {
        effects.legacy_recovery_codes = LegacyRecoveryCodesRemoval::Delete;
    }));
    for (name, slip) in slipped {
        let mut effects = applied.clone();
        slip(&mut effects);
        assert!(!effects.stay_at_stage(), "{name} stays at the stage");
    }
    let mut spent = applied.clone();
    spent.spend_link = Some(MailedLink(&inputs.link));
    assert!(!spent.stay_at_stage(), "a spent link stays at the stage");
    // The product's own hooks stay.
    let mut hooked = applied;
    hooked
        .hooks
        .push(Hook::AccountCreated { display_name: None });
    assert!(hooked.stay_at_stage());
}

/// The page shows every event, so the table is checked with every one of them compiled in
/// (including the feature whose effect the table names).
#[cfg(all(
    feature = "invitations",
    feature = "external",
    feature = "mfa",
    feature = "legacy-recovery-codes"
))]
#[test]
fn the_table_in_the_docs_is_the_code_s() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let inputs = runtime.block_on(inputs());
    table::check(&changes(&inputs), &creations(&inputs), &inputs);
}
