//! The lifecycle over every state and every event: invariants that hold for each pair (not a
//! second copy of the table), and the documentation's table, rendered from [`next`].

#[cfg(feature = "invitations")]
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
        username: UsernamePolicy::ASCII_4_TO_16
            .parse("renamed")
            .expect("a username"),
        address: NormalizedEmail::parse("new@example.test").expect("an address"),
        password,
    }
}

/// Every creation: with and without a password change due.
fn creations(inputs: &Inputs) -> Vec<NewAccount<'_>> {
    [false, true]
        .into_iter()
        .map(|must_change_password| NewAccount {
            username: &inputs.username,
            email: &inputs.address,
            password: &inputs.password,
            must_change_password,
        })
        .collect()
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
fn events(password: &NewPasswordHash) -> Vec<Event<'_>> {
    let mut events = vec![
        Event::ChangeOwnPassword { password },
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
    ];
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
    let mut out = Vec::new();
    for choice in 0.. {
        let mut answered = event.clone();
        let Decision::Need(need) = next(state, &mut answered) else {
            panic!("{state:?}: {event:?} asked, then didn't");
        };
        if !answer(need, choice, declined_before) {
            break;
        }
        out.push(answered);
    }
    out
}

/// Answers `need` with its `choice`-th value; `false` when it has fewer.
fn answer(need: Need<'_, '_>, choice: usize, declined_before: bool) -> bool {
    fn pick<T: Copy>(ask: Ask<'_, T>, values: &[T], choice: usize) -> bool {
        let Some(&value) = values.get(choice) else {
            return false;
        };
        ask.answer(value);
        true
    }
    let permissions = [Permission::Refused, Permission::Allowed];
    match need {
        Need::MayAdminister { ask, .. } if declined_before => {
            pick(ask, &[Permission::Allowed], choice)
        }
        Need::MayAdminister { ask, .. }
        | Need::MayCreate(ask)
        | Need::MayDelete(ask)
        | Need::MayReleaseName(ask) => pick(ask, &permissions, choice),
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
    password: &NewPasswordHash,
    mut visit: impl FnMut(State, &Event<'_>, &Decision<'_, '_>),
) -> usize {
    let batches = batches(changes);
    let mut count = 0;
    for state in states() {
        let events = events(password)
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
        | Event::ChangeOwnPassword { .. } => Vec::new(),
        #[cfg(feature = "invitations")]
        Event::AcceptInvitation => Vec::new(),
    }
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
    let count = every(
        &changes,
        &creations,
        &inputs.hash,
        |state, event, decision| {
            let context = || format!("{state:?} / {event:?}");
            match decision {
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
                    transition_invariants(state, event, transition, &context);
                }
                Decision::Need(_) => panic!("answered: {}", context()),
            }
        },
    );
    assert!(count > 500_000, "the space is explored: {count}");
}

fn transition_invariants(
    state: State,
    event: &Event<'_>,
    transition: &Transition<'_>,
    context: &dyn Fn() -> String,
) {
    let effects = &transition.effects;
    // Only a creation makes an account live from none, and a creation only that.
    match event {
        Event::Create { new, .. } => return creation_invariants(state, new, transition, context),
        #[cfg(feature = "invitations")]
        Event::AcceptInvitation => return acceptance_invariants(state, transition, context),
        _ => {}
    }
    // No other event makes an account live from none, none makes a deleted one live, and only a
    // deletion makes a live one deleted.
    if !matches!(state, State::Live(_)) {
        assert!(!matches!(transition.state, State::Live(_)), "{}", context());
    }
    if matches!(transition.state, State::Deleted(_)) && matches!(state, State::Live(_)) {
        assert!(matches!(event, Event::Delete { .. }), "{}", context());
        assert!(
            matches!(effects.end, End::MarkDeleted { .. }),
            "{}",
            context()
        );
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
    // The end matches the state after it.
    match effects.end {
        End::MarkDeleted { release_name } => assert_eq!(
            transition.state,
            State::Deleted(if release_name {
                DeletedName::Released
            } else {
                DeletedName::Reserved
            }),
            "{}",
            context()
        ),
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
    // Leaving the wait for activation is an activation.
    if matches!(before.standing, Standing::AwaitingActivation(_))
        && !matches!(after.standing, Standing::AwaitingActivation(_))
    {
        assert!(
            changes
                .iter()
                .any(|change| matches!(change, AdminChange::Activate)),
            "{}",
            context()
        );
    }
    // Nothing here proves an address.
    if after.standing == Standing::Proven {
        assert_eq!(before.standing, Standing::Proven, "{}", context());
    }
    // An account that may not sign in becomes one that may only through an administrator's
    // change of its status or activation.
    if !before.may_sign_in() && after.may_sign_in() {
        assert!(
            changes.iter().any(|change| matches!(
                change,
                AdminChange::Activate | AdminChange::Status(AccountStatus::Active)
            )),
            "{}",
            context()
        );
    }
    batch_invariants(event, effects, context);
    review_invariants(before, after, event, effects, context);
    writes_invariants(before, after, effects, context);
}

/// Every new password, the owner's or an administrator's, ends the reset links, and the owner
/// hears of it once.
fn password_invariants(effects: &Effects<'_>, context: &dyn Fn() -> String) {
    if effects
        .writes
        .iter()
        .any(|write| matches!(write, Write::TemporaryPassword(_) | Write::Password(_)))
    {
        assert!(
            effects.links.contains(&Links::PasswordReset),
            "{}",
            context()
        );
        assert_eq!(
            effects
                .audits
                .iter()
                .filter(|audit| audit.notice == Some(Notice::PasswordChanged))
                .count(),
            1,
            "{}",
            context()
        );
    }
}

/// How an access review ends (47, #689): only the reset's session finishing it, or an
/// administrator's temporary password (who vouches for the account); nothing makes one due
/// here (a password reset does). Every other change that ends the sessions leaves it due, so
/// the reset's session ends and the owner resets again.
fn review_invariants(
    before: Live,
    after: Live,
    event: &Event<'_>,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    let finished = effects.writes.contains(&Write::FinishAccessReview);
    let by_owner = matches!(
        event,
        Event::FinishAccessReview {
            session: SessionOrigin::PasswordReset
        }
    );
    let by_temporary_password = batch_of(event)
        .iter()
        .any(|change| matches!(change, AdminChange::TemporaryPassword(..)))
        && effects
            .writes
            .iter()
            .any(|write| matches!(write, Write::TemporaryPassword(_)));
    assert_eq!(
        finished,
        before.access_review == AccessReview::Due && (by_owner || by_temporary_password),
        "{}",
        context()
    );
    assert_eq!(
        after.access_review,
        if finished {
            AccessReview::Done
        } else {
            before.access_review
        },
        "{}",
        context()
    );
    // The administrator's end of a review leaves the account to the temporary password: every
    // session ends, and the next one is restricted to the password change, unless the same
    // administrator waived the change too (47, #720: unconditional), which leaves it unrestricted.
    if finished && !by_owner {
        let waived = batch_of(event).iter().any(|change| {
            matches!(
                change,
                AdminChange::PasswordChange(PasswordChangeDue::Waived)
            )
        });
        let (password, restriction) = if waived {
            (Password::Set, Restriction::None)
        } else {
            (Password::Temporary, Restriction::MustChangePassword)
        };
        assert_eq!(effects.sessions, Some(Sessions::Every), "{}", context());
        assert_eq!(after.password, password, "{}", context());
        assert_eq!(after.restriction(), restriction, "{}", context());
    }
    // The audit names the end of the review once, whoever ended it.
    let audited = effects
        .audits
        .iter()
        .filter(|audit| audit.event == AccountEvent::AccessReviewFinished)
        .count();
    assert_eq!(audited, usize::from(finished), "{}", context());
}

/// A creation: from no account only, to one that may sign in with the password it was given,
/// whose address nobody proved, with nothing pending; its one write is the insert, its one audit
/// the creation, and no notice.
fn creation_invariants(
    state: State,
    new: &NewAccount<'_>,
    transition: &Transition<'_>,
    context: &dyn Fn() -> String,
) {
    assert_eq!(state, State::Absent, "{}", context());
    let State::Live(after) = transition.state else {
        panic!("a creation makes a live account: {}", context());
    };
    assert!(after.may_sign_in(), "{}", context());
    assert_eq!(after.standing, Standing::Assumed, "{}", context());
    assert_eq!(after.email_change, EmailChange::None, "{}", context());
    assert_eq!(after.access_review, AccessReview::Done, "{}", context());
    assert!(after.password.is_set(), "{}", context());
    assert_eq!(
        after.password.must_change(),
        new.must_change_password,
        "{}",
        context()
    );
    assert_eq!(
        transition.effects,
        Effects {
            writes: vec![Write::Create {
                must_change_password: new.must_change_password,
            }],
            audits: vec![Audit::of(AccountEvent::Administered(AdminAction::Create))],
            ..Effects::default()
        },
        "{}",
        context()
    );
}

/// An invitation's acceptance makes an account live from none only, active, its address proven,
/// a password set and nothing due: the insert, then the proof, audited once.
#[cfg(feature = "invitations")]
fn acceptance_invariants(state: State, transition: &Transition<'_>, context: &dyn Fn() -> String) {
    assert_eq!(state, State::Absent, "{}", context());
    let State::Live(after) = transition.state else {
        panic!("an acceptance makes a live account: {}", context());
    };
    assert_eq!(after.status, AccountStatus::Active, "{}", context());
    assert_eq!(after.standing, Standing::Proven, "{}", context());
    assert_eq!(after.password, Password::Set, "{}", context());
    assert_eq!(after.email_change, EmailChange::None, "{}", context());
    assert_eq!(after.access_review, AccessReview::Done, "{}", context());
    assert_eq!(
        transition.effects,
        Effects {
            writes: vec![
                Write::Create {
                    must_change_password: false,
                },
                Write::Prove,
            ],
            audits: vec![Audit::of(AccountEvent::CreatedThroughInvitation)],
            ..Effects::default()
        },
        "{}",
        context()
    );
}

/// What a batch audits and mails.
fn batch_invariants(event: &Event<'_>, effects: &Effects<'_>, context: &dyn Fn() -> String) {
    if let Event::Administer(_) = event {
        // A batch audits each change it names at most once, each audit an administered change,
        // and beside them the end of the access review its temporary password ended, once.
        let mut seen = Vec::new();
        let mut reviews_finished = 0_usize;
        for audit in &effects.audits {
            let action = match audit.event {
                AccountEvent::Administered(action) => action,
                AccountEvent::AccessReviewFinished => {
                    reviews_finished += 1;
                    assert_eq!(audit.notice, None, "{}", context());
                    continue;
                }
                _ => panic!("a batch audits what it administered: {}", context()),
            };
            assert!(!seen.contains(&action), "{}", context());
            seen.push(action);
        }
        assert!(!seen.is_empty(), "{}", context());
        assert_eq!(
            reviews_finished,
            usize::from(effects.writes.contains(&Write::FinishAccessReview)),
            "{}",
            context()
        );
        // The owner hears of every new password, every new address and every removed second
        // factor, once, and of nothing else.
        let notices = |notice: Notice| {
            effects
                .audits
                .iter()
                .filter(|audit| audit.notice == Some(notice))
                .count()
        };
        let new_passwords = effects
            .writes
            .iter()
            .filter(|write| matches!(write, Write::TemporaryPassword(_)))
            .count();
        let new_addresses = effects
            .writes
            .iter()
            .filter(|write| matches!(write, Write::Email { .. }))
            .count();
        assert_eq!(
            notices(Notice::PasswordChanged),
            new_passwords,
            "{}",
            context()
        );
        assert_eq!(
            notices(Notice::EmailChanged),
            new_addresses,
            "{}",
            context()
        );
        assert_eq!(
            notices(Notice::SecondFactorRemoved),
            usize::from(effects.second_factors != FactorRemoval::Keep),
            "{}",
            context()
        );
    }
}

/// Every write is reflected in the state after it: the writes name it, the store writes exactly
/// them.
fn writes_invariants(
    before: Live,
    after: Live,
    effects: &Effects<'_>,
    context: &dyn Fn() -> String,
) {
    for write in &effects.writes {
        match *write {
            Write::PasswordDue { to } => {
                assert_eq!(after.password, to, "{}", context());
            }
            Write::TemporaryPassword(_) => {
                // A waiver after it in the batch leaves it set, no change due.
                let waived = effects
                    .writes
                    .contains(&Write::PasswordDue { to: Password::Set });
                let expected = if waived {
                    Password::Set
                } else {
                    Password::Temporary
                };
                assert_eq!(after.password, expected, "{}", context());
            }
            Write::Password(_) => assert_eq!(after.password, Password::Set, "{}", context()),
            Write::Status(status) => assert_eq!(after.status, status, "{}", context()),
            Write::Activate => assert_eq!(after.standing, Standing::Assumed, "{}", context()),
            Write::Email { standing, .. } => {
                assert_eq!(after.email_change, EmailChange::None, "{}", context());
                match standing {
                    AddressStanding::Assumed => {
                        assert_eq!(after.standing, Standing::Assumed, "{}", context());
                    }
                    AddressStanding::KeepAwaiting => {
                        assert_eq!(after.standing, before.standing, "{}", context());
                    }
                    AddressStanding::Proven => {
                        assert_eq!(after.standing, Standing::Proven, "{}", context());
                    }
                }
            }
            Write::FinishAccessReview => {
                assert_eq!(after.access_review, AccessReview::Done, "{}", context());
            }
            Write::Prove => assert_eq!(after.standing, Standing::Proven, "{}", context()),
            Write::Rename(_) => {}
            Write::Create { .. } => panic!("only a creation inserts: {}", context()),
        }
    }
}

/// The page shows every event, so the table is checked with every one of them compiled in.
#[cfg(feature = "invitations")]
#[test]
fn the_table_in_the_docs_is_the_code_s() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let inputs = runtime.block_on(inputs());
    table::check(&changes(&inputs), &creations(&inputs), &inputs.hash);
}

/// A batch is applied in one order whatever order the product gave: the status first, then the
/// activation, the name, the address, the password, the second factors, the sessions
/// (`AdminChange`'s rank), and its audits name them so.
#[tokio::test]
async fn a_batch_is_applied_in_the_canonical_order() {
    let inputs = inputs().await;
    let all = changes(&inputs);
    let mut given = all.clone();
    given.reverse();
    // One of each kind (a password change required, not waived): a disabled account awaiting
    // activation, enabled and activated.
    let kinds: Vec<AdminChange<'_>> = given
        .iter()
        .copied()
        .filter(|change| {
            !matches!(
                change,
                AdminChange::Status(AccountStatus::Disabled)
                    | AdminChange::TemporaryPassword(_, OtherWaysIn::Keep)
                    | AdminChange::PasswordChange(PasswordChangeDue::Waived)
            )
        })
        .collect();
    let state = State::Live(Live {
        status: AccountStatus::Disabled,
        standing: Standing::AwaitingActivation(Window::Open),
        password: Password::Set,
        email_change: EmailChange::None,
        access_review: AccessReview::Done,
    });
    let mut event = Event::Administer(AdminBatch::new(&kinds));
    let transition = loop {
        match next(state, &mut event) {
            Decision::Need(Need::MayAdminister { ask, .. }) => ask.answer(Permission::Allowed),
            Decision::Need(Need::ClaimName { ask, .. }) => ask.answer(NameClaim::Free),
            Decision::Need(Need::CheckAddress { ask, .. }) => ask.answer(AddressCheck::Free),
            Decision::Need(Need::RemoveSecondFactors(ask)) => {
                ask.answer(SecondFactorsRemoval::Removed);
            }
            Decision::Next(transition) => break transition,
            decision => panic!("the batch is written, not {decision:?}"),
        }
    };
    let audited: Vec<AdminAction> = transition
        .effects
        .audits
        .iter()
        .filter_map(|audit| match audit.event {
            AccountEvent::Administered(action) => Some(action),
            _ => None,
        })
        .collect();
    assert_eq!(
        audited,
        [
            AdminAction::Enable,
            AdminAction::Activate,
            AdminAction::Rename,
            AdminAction::Email,
            AdminAction::TemporaryPassword,
            AdminAction::RequirePasswordChange,
            AdminAction::RemoveSecondFactor,
            AdminAction::EndSessions,
        ]
    );
}

/// While the access review is due, only the reset's sign-in goes on (47, 2026-12-11): any other
/// is refused with its own reason, so the reset's session stays the account's only one. A sign-in
/// that goes on writes nothing; an account that may not sign in, or none, opens no session.
#[test]
fn only_the_resets_sign_in_goes_on_while_the_review_is_due() {
    for state in states() {
        for origin in [SessionOrigin::PasswordReset, SessionOrigin::SignIn] {
            let mut event = Event::SignIn { origin };
            let decision = next(state, &mut event);
            let expected = match state {
                State::Live(live) if !live.may_sign_in() => Some(Reason::MayNotSignIn),
                State::Live(live)
                    if live.access_review == AccessReview::Due
                        && origin == SessionOrigin::SignIn =>
                {
                    Some(Reason::AccessReviewInProgress)
                }
                State::Live(_) => None,
                State::Absent | State::Deleted(_) => Some(Reason::NoAccount),
            };
            match (decision, expected) {
                (Decision::Next(transition), None) => {
                    assert_eq!(transition.state, state, "{state:?} / {origin:?}");
                    assert_eq!(
                        transition.effects,
                        Effects::default(),
                        "{state:?} / {origin:?}"
                    );
                }
                (Decision::Refused(refusal), Some(reason)) => {
                    assert_eq!(refusal.reason, reason, "{state:?} / {origin:?}");
                    assert!(refusal.audits.is_empty(), "{state:?} / {origin:?}");
                }
                (decision, expected) => {
                    panic!("{state:?} / {origin:?}: {decision:?}, expected {expected:?}")
                }
            }
        }
    }
}

/// The administrator's waiver of a password change (47, #720), unconditional: from every live
/// state, a due change is cleared (the password stays, set or not), the sessions end, the
/// waiver is audited and the next sessions are not restricted to the change (a due access review
/// still restricts them to it); with none due, nothing to do. After a temporary password in the
/// same batch, the temporary password stays, no change is due and a due review ends (the
/// temporary password ends it): it signs in unrestricted.
#[tokio::test]
async fn a_waiver_clears_a_due_change_and_keeps_the_password() {
    let inputs = inputs().await;
    let waived = AdminChange::PasswordChange(PasswordChangeDue::Waived);
    let temporary = AdminChange::TemporaryPassword(&inputs.hash, OtherWaysIn::Keep);
    for state in states() {
        let State::Live(before) = state else {
            continue;
        };
        for batch in [vec![waived], vec![waived, temporary]] {
            let context = || format!("{state:?} / {batch:?}");
            let mut event = Event::Administer(AdminBatch::new(&batch));
            let decision = loop {
                let decision = next(state, &mut event);
                if let Decision::Need(Need::MayAdminister { ask, .. }) = decision {
                    ask.answer(Permission::Allowed);
                } else {
                    break decision;
                }
            };
            let with_temporary = batch.len() == 2;
            if with_temporary && before.status == AccountStatus::Disabled {
                assert!(matches!(decision, Decision::Refused(_)), "{}", context());
                continue;
            }
            if !with_temporary && !before.password.must_change() {
                let Decision::Refused(refusal) = decision else {
                    panic!("nothing to waive: {}", context());
                };
                assert_eq!(refusal.reason, Reason::NothingToDo, "{}", context());
                assert!(refusal.audits.is_empty(), "{}", context());
                continue;
            }
            let Decision::Next(transition) = decision else {
                panic!("waived: {}", context());
            };
            let State::Live(after) = transition.state else {
                panic!("stays live: {}", context());
            };
            let expected = if with_temporary || before.password.is_set() {
                Password::Set
            } else {
                Password::None
            };
            assert_eq!(after.password, expected, "{}", context());
            assert!(
                transition
                    .effects
                    .writes
                    .contains(&Write::PasswordDue { to: expected }),
                "{}",
                context()
            );
            assert_eq!(
                transition.effects.sessions,
                Some(Sessions::Every),
                "{}",
                context()
            );
            assert!(
                transition
                    .effects
                    .audits
                    .contains(&Audit::of(AccountEvent::Administered(
                        AdminAction::WaivePasswordChange
                    ))),
                "{}",
                context()
            );
            assert_ne!(
                after.restriction(),
                Restriction::MustChangePassword,
                "{}",
                context()
            );
        }
    }
}
