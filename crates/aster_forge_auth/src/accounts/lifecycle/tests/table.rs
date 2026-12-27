//! The documentation's transition table, rendered from [`next`]: each event with its facts
//! answered, the states grouped by what it does to them.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    clippy::string_slice,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::super::*;
use super::Inputs;
use crate::accounts::{AccountStatus, NewAccount};

const START: &str = "<!-- lifecycle-table:start -->";
const END: &str = "<!-- lifecycle-table:end -->";
const UPDATE: &str = "ASTER_FORGE_UPDATE_LIFECYCLE_TABLE";

/// Compares the table in the crate's documentation page with the one rendered now; with
/// `ASTER_FORGE_UPDATE_LIFECYCLE_TABLE=1`, writes it.
///
/// The page is found from `CARGO_MANIFEST_DIR` in the workspace (`../../docs/...`): this test runs
/// in the repository, not from a packaged crate, which ships no docs.
pub(super) fn check(changes: &[AdminChange<'_>], creations: &[NewAccount<'_>], inputs: &Inputs) {
    let path = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/src/content/docs/crates/aster_forge_auth.md"
    ));
    // LF whatever the checkout made of the page (`.gitattributes` asks for LF; a local
    // `core.autocrlf` may not).
    let page = std::fs::read_to_string(path)
        .expect("the documentation page")
        .replace("\r\n", "\n");
    let (Some(start), Some(end)) = (page.find(START), page.find(END)) else {
        panic!("{} has no {START} … {END} section", path.display());
    };
    let rendered = render(changes, creations, inputs);
    let current = &page[start + START.len()..end];
    if std::env::var(UPDATE).is_ok_and(|value| value == "1") {
        let updated = format!("{}{START}{rendered}{}", &page[..start], &page[end..]);
        std::fs::write(path, updated).expect("written");
        return;
    }
    assert!(
        current == rendered,
        "the lifecycle table in {} is not the code's: regenerate it with {UPDATE}=1",
        path.display()
    );
}

/// What a table row answers when [`next`] asks; a question without an answer here is the
/// row's outcome.
#[derive(Clone, Copy, Default)]
struct Answers {
    permission: Option<Permission>,
    claim: Option<NameClaim>,
    address: Option<AddressCheck>,
    removal: Option<SecondFactorsRemoval>,
    unactivated: Option<ExpiredRegistration>,
}

impl Answers {
    const fn allowed() -> Self {
        Self {
            permission: Some(Permission::Allowed),
            claim: None,
            address: None,
            removal: None,
            unactivated: None,
        }
    }

    const fn refused() -> Self {
        Self {
            permission: Some(Permission::Refused),
            ..Self::allowed()
        }
    }

    /// Answers `need`, or names it when this row has no answer.
    fn answer(self, need: Need<'_, '_>) -> Result<(), &'static str> {
        fn give<T>(
            ask: Ask<'_, T>,
            value: Option<T>,
            name: &'static str,
        ) -> Result<(), &'static str> {
            let value = value.ok_or(name)?;
            ask.answer(value);
            Ok(())
        }
        match need {
            Need::MayAdminister { ask, .. } => give(ask, self.permission, "MayAdminister"),
            Need::MayCreate(ask) => give(ask, self.permission, "MayCreate"),
            Need::MayDelete(ask) => give(ask, self.permission, "MayDelete"),
            Need::MayReleaseName(ask) => give(ask, self.permission, "MayReleaseName"),
            Need::ClaimName { ask, .. } => give(ask, self.claim, "ClaimName"),
            Need::CheckAddress { ask, .. } => give(ask, self.address, "CheckAddress"),
            Need::RemoveSecondFactors(ask) => give(ask, self.removal, "RemoveSecondFactors"),
            Need::RemoveUnactivated(ask) => give(ask, self.unactivated, "RemoveUnactivated"),
            Need::Admits(ask) => give(ask, self.permission, "Admits"),
            Need::AdmitsNewAddress { ask, .. } => give(ask, self.permission, "AdmitsNewAddress"),
            // Every row's reset carries its hash.
            Need::NewPasswordHash(_) => Err("NewPasswordHash"),
        }
    }
}

/// A row of the table: its title, the event, and what it answers.
type Row<'a> = (String, Event<'a>, Answers);

/// The events of the table, each with its answers and its title.
fn events<'a>(
    changes: &'a [AdminChange<'a>],
    creations: &'a [NewAccount<'a>],
    inputs: &'a Inputs,
) -> Vec<Row<'a>> {
    let mut events: Vec<Row<'a>> = creations
        .iter()
        .map(|new| {
            let mut title = String::from("Create");
            if new.status == AccountStatus::Disabled {
                title.push_str(", disabled");
            }
            if new.must_change_password {
                title.push_str(", a password change due");
            }
            (
                title,
                Event::Create { new, allowed: None },
                Answers::allowed(),
            )
        })
        .collect();
    events.push((
        "Accept an invitation".to_owned(),
        Event::AcceptInvitation,
        Answers::default(),
    ));
    for (authoritative, title) in [
        (
            true,
            "Create through a provider authoritative for the address",
        ),
        (
            false,
            "Create through a provider that reports the address verified",
        ),
    ] {
        for (password_change, suffix) in [
            (PasswordChangeDue::Waived, ""),
            (PasswordChangeDue::Required, ", a password change due"),
        ] {
            events.push((
                format!("{title}{suffix}"),
                Event::CreateThroughProvider {
                    authoritative,
                    display_name: None,
                    password_change,
                },
                Answers::default(),
            ));
        }
    }
    events.push((
        "Prove the address through a provider".to_owned(),
        Event::ProveThroughProvider,
        Answers::default(),
    ));
    events.push((
        "Prove the address by an email code".to_owned(),
        Event::ProveByEmailCode,
        Answers::default(),
    ));
    if let Some(new) = creations.first() {
        events.push((
            "Create, declined by the product".to_owned(),
            Event::Create { new, allowed: None },
            Answers::refused(),
        ));
    }
    events.extend(link_rows(inputs));
    events.extend(email_change_rows(inputs));
    events.extend(administered(changes));
    events.extend(upkeep());
    events
}

/// The owner's own password change, and the events of the mails (a reset and an activation by
/// their links, the deliveries of the queued mails), each way the link and the product answer.
fn link_rows(inputs: &Inputs) -> Vec<Row<'_>> {
    let mut rows = vec![(
        "Change own password".to_owned(),
        Event::ChangeOwnPassword {
            password: &inputs.hash,
        },
        Answers::default(),
    )];
    for (address_matches, password_sign_in, answers, title) in [
        (true, true, Answers::allowed(), "Confirm a reset, admitted"),
        (
            true,
            true,
            Answers::refused(),
            "Confirm a reset, not admitted",
        ),
        (
            false,
            true,
            Answers::allowed(),
            "Confirm a reset, the link's address not the account's",
        ),
        (
            true,
            false,
            Answers::allowed(),
            "Confirm a reset, password sign-in off",
        ),
    ] {
        rows.push((
            title.to_owned(),
            Event::ConfirmReset {
                link: MailedLink(&inputs.link),
                password: Some(&inputs.hash),
                address_matches,
                password_sign_in,
                admitted: None,
            },
            answers,
        ));
    }
    for (address_matches, version_matches, answers, title) in [
        (
            true,
            true,
            Answers::allowed(),
            "Confirm an activation, admitted",
        ),
        (
            true,
            true,
            Answers::refused(),
            "Confirm an activation, not admitted",
        ),
        (
            false,
            true,
            Answers::allowed(),
            "Confirm an activation, the link's address not the account's",
        ),
        (
            true,
            false,
            Answers::allowed(),
            "Confirm an activation, the session version moved",
        ),
    ] {
        rows.push((
            title.to_owned(),
            Event::ConfirmActivation {
                link: MailedLink(&inputs.link),
                address_matches,
                version_matches,
                admitted: None,
            },
            answers,
        ));
    }
    for (address_matches, title) in [
        (true, "A wrong password on an activation link"),
        (
            false,
            "A wrong password on an activation link, the link's address not the account's",
        ),
    ] {
        rows.push((
            title.to_owned(),
            Event::FailActivation { address_matches },
            Answers::default(),
        ));
    }
    rows.extend(delivery_rows());
    rows
}

/// The owner's email change: the request, the cancellation and the confirmation by its link,
/// each way the link, the product and the address answer.
fn email_change_rows(inputs: &Inputs) -> Vec<Row<'_>> {
    let mut rows = Vec::new();
    for (own, answers, title) in [
        (
            false,
            Answers::allowed(),
            "Request an email change, admitted",
        ),
        (
            false,
            Answers::refused(),
            "Request an email change, not admitted",
        ),
        (
            true,
            Answers::allowed(),
            "Request an email change to the own address, admitted",
        ),
    ] {
        rows.push((
            title.to_owned(),
            Event::RequestEmailChange {
                address: &inputs.address,
                own,
                binding: None,
                admitted: None,
            },
            answers,
        ));
    }
    for (binding, answers, title) in [
        (
            Some(LinkBinding::Current),
            Answers::allowed(),
            "Resend an email change, its link still bound",
        ),
        (
            Some(LinkBinding::Moved),
            Answers::default(),
            "Resend an email change, its link unbound or bound elsewhere",
        ),
    ] {
        rows.push((
            title.to_owned(),
            Event::RequestEmailChange {
                address: &inputs.address,
                own: false,
                binding,
                admitted: None,
            },
            answers,
        ));
    }
    rows.push((
        "Cancel an email change".to_owned(),
        Event::CancelEmailChange,
        Answers::default(),
    ));
    let checked = |address| Answers {
        address: Some(address),
        ..Answers::allowed()
    };
    for (pending, answers, title) in [
        (
            true,
            checked(AddressCheck::Free),
            "Confirm an email change, admitted, the address free",
        ),
        (
            true,
            checked(AddressCheck::Same),
            "Confirm an email change, admitted, the address the account's own",
        ),
        (
            true,
            checked(AddressCheck::Taken),
            "Confirm an email change, admitted, the address taken meanwhile",
        ),
        (
            true,
            Answers::refused(),
            "Confirm an email change, not admitted",
        ),
        (
            false,
            Answers::allowed(),
            "Confirm an email change, the link's address not the pending one",
        ),
    ] {
        rows.push((
            title.to_owned(),
            Event::ConfirmEmailChange {
                link: MailedLink(&inputs.link),
                address: pending.then_some(&inputs.address),
                admitted: None,
                check: None,
            },
            answers,
        ));
    }
    rows
}

/// The registrations, each way the policy answers, and the deliveries of the queued mails, each
/// way the product answers.
fn delivery_rows<'a>() -> Vec<Row<'a>> {
    let mut rows = Vec::new();
    for (awaits_activation, password_sign_in, title) in [
        (true, true, "Register, awaiting activation"),
        (false, true, "Register, assumed"),
        (true, false, "Register, password sign-in off"),
    ] {
        rows.push((
            title.to_owned(),
            Event::Register {
                awaits_activation,
                password_sign_in,
            },
            Answers::default(),
        ));
    }
    for (delivery, answers, title) in [
        (
            Delivery::PasswordReset,
            Answers::allowed(),
            "Deliver a reset link, admitted",
        ),
        (
            Delivery::PasswordReset,
            Answers::refused(),
            "Deliver a reset link, not admitted",
        ),
        (
            Delivery::Activation,
            Answers::allowed(),
            "Deliver an activation link, admitted",
        ),
        (
            Delivery::AddressTaken,
            Answers::allowed(),
            "Deliver an address-taken notice, admitted",
        ),
    ] {
        rows.push((
            title.to_owned(),
            Event::Deliver {
                delivery,
                admitted: None,
            },
            answers,
        ));
    }
    rows
}

/// Each administrative change alone, the product allowing it, each fact every way.
fn administered<'a>(changes: &'a [AdminChange<'a>]) -> Vec<Row<'a>> {
    let mut events = Vec::new();
    let allowed = Answers::allowed();
    for change in changes {
        let single = std::slice::from_ref(change);
        let title = format!("Administer: {}", describe(change));
        let facts: Vec<(&str, Answers)> = match change {
            AdminChange::Rename(_) => [
                ("the name is free", NameClaim::Free),
                ("the name is the account's", NameClaim::Same),
                ("the name is taken", NameClaim::Taken),
            ]
            .into_iter()
            .map(|(fact, claim)| {
                (
                    fact,
                    Answers {
                        claim: Some(claim),
                        ..allowed
                    },
                )
            })
            .collect(),
            AdminChange::Email(_) => [
                ("the address is free", AddressCheck::Free),
                ("the address is the account's", AddressCheck::Same),
                ("the address is taken", AddressCheck::Taken),
            ]
            .into_iter()
            .map(|(fact, address)| {
                (
                    fact,
                    Answers {
                        address: Some(address),
                        ..allowed
                    },
                )
            })
            .collect(),
            AdminChange::RemoveSecondFactor => [
                ("some removed", SecondFactorsRemoval::Removed),
                ("none there", SecondFactorsRemoval::NoneFound),
            ]
            .into_iter()
            .map(|(fact, removal)| {
                (
                    fact,
                    Answers {
                        removal: Some(removal),
                        ..allowed
                    },
                )
            })
            .collect(),
            _ => vec![("", allowed)],
        };
        for (fact, answers) in facts {
            let title = if fact.is_empty() {
                title.clone()
            } else {
                format!("{title} ({fact})")
            };
            events.push((title, Event::Administer(AdminBatch::new(single)), answers));
        }
    }
    events.push((
        "Administer: PasswordChange(Required), declined by the product (any declined change is \
         refused the same way, audited as itself)"
            .to_owned(),
        Event::Administer(AdminBatch::new(&changes[..1])),
        Answers::refused(),
    ));
    events
}

/// The deletion, the release of a name, the upkeep's removal and the access review.
fn upkeep<'a>() -> Vec<Row<'a>> {
    let mut events = Vec::new();
    for (name, title) in [
        (NameAfterDeletion::Reserve, "Delete, the name reserved"),
        (NameAfterDeletion::Release, "Delete, the name released"),
    ] {
        events.push((
            title.to_owned(),
            Event::Delete {
                name,
                allowed: None,
            },
            Answers::allowed(),
        ));
    }
    events.push((
        "Delete, declined by the product".to_owned(),
        Event::Delete {
            name: NameAfterDeletion::Reserve,
            allowed: None,
        },
        Answers::refused(),
    ));
    events.push((
        "ReleaseName".to_owned(),
        Event::ReleaseName { allowed: None },
        Answers::allowed(),
    ));
    events.push((
        "ReleaseName, declined by the product".to_owned(),
        Event::ReleaseName { allowed: None },
        Answers::refused(),
    ));
    for (holder, unactivated, title) in [
        (
            Holder::None,
            None,
            "RemoveUnactivated: no live account has the name",
        ),
        (
            Holder::Named,
            None,
            "RemoveUnactivated: the account named, its window over, removal asked",
        ),
        (
            Holder::Named,
            Some(ExpiredRegistration::Remove),
            "RemoveUnactivated: the product removes it",
        ),
        (
            Holder::Named,
            Some(ExpiredRegistration::Keep),
            "RemoveUnactivated: the product keeps it",
        ),
        (
            Holder::Renamed,
            None,
            "RemoveUnactivated: the account was renamed meanwhile",
        ),
    ] {
        events.push((
            title.to_owned(),
            Event::RemoveUnactivated {
                holder,
                remove: None,
            },
            Answers {
                unactivated,
                ..Answers::default()
            },
        ));
    }
    for session in [SessionOrigin::PasswordReset, SessionOrigin::SignIn] {
        events.push((
            format!("FinishAccessReview (in a session opened by {session:?})"),
            Event::FinishAccessReview { session },
            Answers::default(),
        ));
    }
    for origin in [SessionOrigin::PasswordReset, SessionOrigin::SignIn] {
        events.push((
            format!("SignIn (started by {origin:?})"),
            Event::SignIn { origin },
            Answers::default(),
        ));
    }
    events
}

/// What `event` does to an account in `state`, `answers` given as it asks: one cell.
fn decided(state: State, event: &Event<'_>, answers: Answers) -> String {
    let mut event = event.clone();
    loop {
        match next(state, &mut event) {
            Decision::Need(need) => {
                if let Err(asked) = answers.answer(need) {
                    return format!("needs {asked}");
                }
            }
            decision => return outcome(state, &decision),
        }
    }
}

fn describe(change: &AdminChange<'_>) -> String {
    match change {
        AdminChange::PasswordChange(due) => format!("PasswordChange({due:?})"),
        AdminChange::TemporaryPassword(_, ways) => format!("TemporaryPassword({ways:?})"),
        AdminChange::Status(status) => format!("Status({status:?})"),
        AdminChange::EndSessions => "EndSessions".to_owned(),
        AdminChange::Activate => "Activate".to_owned(),
        AdminChange::Prove => "Prove".to_owned(),
        AdminChange::Unprove => "Unprove".to_owned(),
        AdminChange::RemoveSecondFactor => "RemoveSecondFactor".to_owned(),
        AdminChange::Rename(_) => "Rename".to_owned(),
        AdminChange::Email(_) => "Email".to_owned(),
    }
}

/// The whole table: one section per event.
fn render(changes: &[AdminChange<'_>], creations: &[NewAccount<'_>], inputs: &Inputs) -> String {
    let mut out = String::from("\n");
    for (title, event, answers) in events(changes, creations, inputs) {
        let mut groups: BTreeMap<String, Vec<State>> = BTreeMap::new();
        for state in super::states() {
            groups
                .entry(decided(state, &event, answers))
                .or_default()
                .push(state);
        }
        let _ = writeln!(out, "\n#### {title}\n");
        out.push_str("| State | Outcome |\n| --- | --- |\n");
        let mut rows: Vec<(String, String)> = Vec::new();
        for (outcome, states) in groups {
            for row in rows_of(&states) {
                rows.push((row, outcome.clone()));
            }
        }
        rows.sort();
        for (row, outcome) in rows {
            let _ = writeln!(out, "| {row} | {outcome} |");
        }
    }
    out.push('\n');
    out
}

/// A decision, as one cell (a question is [`decided`]'s).
fn outcome(before: State, decision: &Decision<'_, '_>) -> String {
    match decision {
        Decision::Need(_) => "needs an answer".to_owned(),
        Decision::Refused(refusal) => {
            let mut cell = format!("refused: {:?}", refusal.reason);
            for audit in &refusal.audits {
                let _ = write!(cell, "; audit {}", audit.event.as_str());
            }
            cell
        }
        Decision::Next(transition) => {
            let mut parts = vec![changed(before, transition.state)];
            let effects = &transition.effects;
            if !effects.writes.is_empty() {
                let writes: Vec<String> = effects.writes.iter().map(write_name).collect();
                parts.push(format!("write {}", writes.join(", ")));
            }
            if let Some(sessions) = effects.sessions {
                parts.push(format!("sessions {sessions:?}"));
            }
            match effects.second_factors {
                FactorRemoval::Keep => {}
                FactorRemoval::Remove => parts.push("second factors removed".to_owned()),
                FactorRemoval::Removed => {
                    parts.push("second factors removed (as asked)".to_owned());
                }
            }
            #[cfg(feature = "legacy-recovery-codes")]
            match effects.legacy_recovery_codes {
                LegacyRecoveryCodesRemoval::Keep => {}
                LegacyRecoveryCodesRemoval::Delete => {
                    parts.push("legacy recovery codes removed".to_owned());
                }
            }
            match effects.allowances {
                Allowances::Keep => {}
                Allowances::Delete => parts.push("allowances cleared".to_owned()),
                Allowances::Clear(purpose) => parts.push(format!("allowance {purpose:?} cleared")),
            }
            if effects.spend_link.is_some() {
                parts.push("link spent".to_owned());
            }
            if !effects.links.is_empty() {
                let links: Vec<String> = effects
                    .links
                    .iter()
                    .map(|links| match links {
                        Links::Of(purpose) => format!("{purpose:?}"),
                        Links::All => "All".to_owned(),
                    })
                    .collect();
                parts.push(format!("links [{}]", links.join(", ")));
            }
            if !effects.hooks.is_empty() {
                parts.push(format!("hooks {:?}", effects.hooks));
            }
            if effects.purge == Purge::Queue {
                parts.push("purge queued".to_owned());
            }
            for audit in &effects.audits {
                match audit.notice {
                    Some(notice) => parts.push(format!(
                        "audit {} with notice {notice:?}",
                        audit.event.as_str()
                    )),
                    None => parts.push(format!("audit {}", audit.event.as_str())),
                }
            }
            if effects.end != End::Keep {
                parts.push(format!("end {:?}", effects.end));
            }
            parts.retain(|part| !part.is_empty());
            parts.join("; ")
        }
    }
}

fn write_name(write: &Write<'_>) -> String {
    match write {
        Write::Create {
            standing,
            must_change_password,
            status,
        } => format!(
            "Create({standing:?}, must_change_password: {must_change_password}, status: {status:?})"
        ),
        Write::TemporaryPassword(_) => "TemporaryPassword".to_owned(),
        Write::Password(_) => "Password".to_owned(),
        Write::Reset(_) => "Reset".to_owned(),
        Write::Rename(_) => "Rename".to_owned(),
        Write::Email { standing, .. } => format!("Email({standing:?})"),
        Write::PendingEmail(Some(_)) => "PendingEmail(the new address)".to_owned(),
        Write::PendingEmail(None) => "PendingEmail(none)".to_owned(),
        other => format!("{other:?}"),
    }
}

/// What changed from `before` to `after`.
fn changed(before: State, after: State) -> String {
    match (before, after) {
        (State::Live(before), State::Live(after)) => {
            let mut parts = Vec::new();
            if before.status != after.status {
                parts.push(format!("→ {:?}", after.status));
            }
            if before.standing != after.standing {
                parts.push(format!("→ {:?}", after.standing));
            }
            if before.password != after.password {
                parts.push(format!("→ password {:?}", after.password));
            }
            if before.email_change != after.email_change {
                parts.push(format!("→ email change {:?}", after.email_change));
            }
            if before.access_review != after.access_review {
                parts.push(format!("→ access review {:?}", after.access_review));
            }
            if parts.is_empty() {
                "state unchanged".to_owned()
            } else {
                parts.join(", ")
            }
        }
        (State::Absent, State::Live(after)) => format!("→ live: {}", dims(after).join(", ")),
        (before, after) if before == after => "state unchanged".to_owned(),
        (_, after) => format!("→ {after:?}"),
    }
}

/// The dimensions of a live state, as rendered values, for grouping.
fn dims(live: Live) -> [String; 5] {
    [
        format!("{:?}", live.status),
        format!("{:?}", live.standing),
        format!("{:?}", live.password),
        format!("email change {:?}", live.email_change),
        format!("access review {:?}", live.access_review),
    ]
}

/// Every value of each dimension, in order.
fn universe() -> [Vec<String>; 5] {
    let mut all: [Vec<String>; 5] = Default::default();
    for state in super::states() {
        if let State::Live(live) = state {
            for (index, value) in dims(live).into_iter().enumerate() {
                if !all[index].contains(&value) {
                    all[index].push(value);
                }
            }
        }
    }
    all
}

/// `states` as few rows as it takes: products of value sets, "any" for a whole dimension.
fn rows_of(states: &[State]) -> Vec<String> {
    let mut rows: Vec<String> = states
        .iter()
        .filter(|state| !matches!(state, State::Live(_)))
        .map(|state| format!("{state:?}"))
        .collect();
    let live: Vec<[String; 5]> = states
        .iter()
        .filter_map(|state| match state {
            State::Live(live) => Some(dims(*live)),
            State::Absent | State::Deleted(_) => None,
        })
        .collect();
    if !live.is_empty() {
        factor(&live, &universe(), &mut rows);
    }
    rows
}

fn factor(set: &[[String; 5]], universe: &[Vec<String>; 5], rows: &mut Vec<String>) {
    let projections: Vec<Vec<String>> = (0..5)
        .map(|dim| {
            universe[dim]
                .iter()
                .filter(|value| set.iter().any(|state| &state[dim] == *value))
                .cloned()
                .collect()
        })
        .collect();
    let product: usize = projections.iter().map(Vec::len).product();
    if product == set.len() {
        let cells: Vec<String> = projections
            .iter()
            .enumerate()
            .filter(|(dim, values)| values.len() < universe[*dim].len())
            .map(|(_, values)| values.join(" / "))
            .collect();
        rows.push(if cells.is_empty() {
            "any live".to_owned()
        } else {
            format!("live: {}", cells.join(", "))
        });
        return;
    }
    let dim = (0..5)
        .find(|&dim| projections[dim].len() > 1)
        .expect("a set that is not a product varies somewhere");
    for value in &projections[dim] {
        let part: Vec<[String; 5]> = set
            .iter()
            .filter(|state| &state[dim] == value)
            .cloned()
            .collect();
        factor(&part, universe, rows);
    }
}
