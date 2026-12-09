//! Judging legacy rows: what each becomes in the account table, or why it cannot, with a fix.

use std::collections::{BTreeMap, BTreeSet};

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::{Username, UsernamePolicy};
use chrono::{DateTime, Utc};

use super::report::{
    AccountFix, CredentialCount, ImportField, ImportProblem, ImportRefusal, ImportReport,
    UnverifiedAccount,
};
use super::source::SourceRow;
use super::{AccountImport, PublicIdSource};
use crate::accounts::{AccountStatus, EmailStanding};
use crate::{AccountId, AccountPublicId};

/// The most suffixes tried for a proposed username.
const SUFFIX_ATTEMPTS: u32 = 1000;

/// One legacy row as its account: what the copy writes.
pub(in crate::accounts) struct ImportedAccount {
    pub(in crate::accounts) id: AccountId,
    pub(in crate::accounts) public_id: AccountPublicId,
    pub(in crate::accounts) username: String,
    pub(in crate::accounts) email: String,
    pub(in crate::accounts) standing: EmailStanding,
    pub(in crate::accounts) password_hash: Option<String>,
    pub(in crate::accounts) status: AccountStatus,
    pub(in crate::accounts) must_change_password: bool,
    pub(in crate::accounts) session_version: i64,
    pub(in crate::accounts) created_at: DateTime<Utc>,
    pub(in crate::accounts) updated_at: DateTime<Utc>,
}

/// Every legacy row judged: the accounts to write when nothing is refused, and the report.
pub(super) struct Judged {
    pub(super) accounts: Vec<ImportedAccount>,
    pub(super) report: ImportReport,
}

/// The judging of one run: the canonical keys already given out (the lowest id keeps a shared
/// one), the refusals so far, and which of them are usernames to propose a name for.
#[derive(Default)]
struct Judge {
    usernames: BTreeMap<String, AccountId>,
    emails: BTreeMap<String, AccountId>,
    refused: Vec<ImportRefusal>,
    name_fixes: Vec<usize>,
}

impl Judge {
    /// `canonical`, the parsed form of `stored`, unless it does not parse or another row holds it.
    fn claim(
        &mut self,
        account: AccountId,
        field: ImportField,
        stored: Option<&str>,
        canonical: Result<String, ImportProblem>,
    ) -> Option<String> {
        let holders = if field == ImportField::Username {
            &mut self.usernames
        } else {
            &mut self.emails
        };
        let problem = match canonical {
            Ok(value) => {
                let Some(&by) = holders.get(&value) else {
                    holders.insert(value.clone(), account);
                    return Some(value);
                };
                ImportProblem::Taken { by }
            }
            Err(problem) => problem,
        };
        if field == ImportField::Username {
            self.name_fixes.push(self.refused.len());
        }
        self.refused.push(refusal(account, field, stored, problem));
        None
    }

    /// Refuses `field` of `account`, proposing `fix`.
    fn refuse(
        &mut self,
        account: AccountId,
        field: ImportField,
        stored: Option<&str>,
        problem: ImportProblem,
        fix: Option<AccountFix>,
    ) {
        self.refused.push(ImportRefusal {
            proposed: fix,
            ..refusal(account, field, stored, problem)
        });
    }

    /// The row's status, session version and public id, refusing what the account table cannot
    /// hold.
    fn rest(
        &mut self,
        public_ids: PublicIdSource,
        row: &SourceRow,
    ) -> (Option<AccountStatus>, Option<AccountPublicId>) {
        let id = AccountId::new(row.id);
        let status = match row.status.as_deref() {
            Some("active") => Some(AccountStatus::Active),
            Some("disabled") => Some(AccountStatus::Disabled),
            other => {
                self.refuse(
                    id,
                    ImportField::Status,
                    other,
                    ImportProblem::UnknownStatus,
                    // Only the operator knows what the product meant: active or disabled.
                    None,
                );
                None
            }
        };
        if row.session_version < 1 || row.session_version == i64::MAX {
            self.refuse(
                id,
                ImportField::SessionVersion,
                Some(row.session_version.to_string().as_str()),
                if row.session_version < 1 {
                    ImportProblem::BelowOne
                } else {
                    ImportProblem::AtTheLargest
                },
                Some(AccountFix::ResetSessionVersion),
            );
        }
        let public_id = match public_ids {
            PublicIdSource::Generate => Some(AccountPublicId::generate()),
            PublicIdSource::Column(_) => {
                let parsed = row.public_id.as_deref().and_then(public_id);
                if parsed.is_none() {
                    self.refuse(
                        id,
                        ImportField::PublicId,
                        row.public_id.as_deref(),
                        ImportProblem::NotAPublicId,
                        Some(AccountFix::NewPublicId),
                    );
                }
                parsed
            }
        };
        (status, public_id)
    }
}

/// Judges `rows` (by id). `linked` counts each account's linked identities, `credentials` each
/// listed table's rows per account.
pub(super) fn judge(
    import: &AccountImport,
    rows: &[SourceRow],
    linked: &BTreeMap<i64, u64>,
    credentials: &[BTreeMap<i64, u64>],
) -> Judged {
    let mut judge = Judge::default();
    let mut accounts = Vec::with_capacity(rows.len());
    let mut unverified = Vec::new();
    for row in rows {
        let id = AccountId::new(row.id);
        let before = judge.refused.len();
        let username = judge.claim(
            id,
            ImportField::Username,
            row.username.as_deref(),
            username(import.policy, row.username.as_deref()).map(Username::into_string),
        );
        let email = judge.claim(
            id,
            ImportField::Email,
            row.email.as_deref(),
            email(row.email.as_deref()).map(NormalizedEmail::into_string),
        );
        let (status, public_id) = judge.rest(import.public_id, row);
        let linked_identities = linked.get(&row.id).copied().unwrap_or(0);
        // §1.3: who stands behind the address, and whether the stored hash still signs in.
        let (standing, password_hash) = match row.email_verified_at {
            Some(_) => (EmailStanding::Assumed, stored_hash(row)),
            None if linked_identities > 0 => (EmailStanding::Unchecked, None),
            None => (EmailStanding::AwaitingActivation, stored_hash(row)),
        };
        if row.email_verified_at.is_none() {
            unverified.push(UnverifiedAccount {
                account: id,
                username: row.username.clone().unwrap_or_default(),
                email: row.email.clone().unwrap_or_default(),
                standing: standing.kind(),
                linked_identities,
                credentials: import
                    .credentials
                    .iter()
                    .zip(credentials)
                    .map(|(listed, counts)| CredentialCount {
                        label: listed.label,
                        count: counts.get(&row.id).copied().unwrap_or(0),
                    })
                    .collect(),
            });
        }
        if judge.refused.len() != before {
            continue;
        }
        if let (Some(username), Some(email), Some(status), Some(public_id)) =
            (username, email, status, public_id)
        {
            accounts.push(ImportedAccount {
                id,
                public_id,
                username,
                email,
                standing,
                password_hash,
                status,
                must_change_password: row.must_change_password,
                // One on: every token the product issued under the old version ends at the
                // upgrade, also those that check nothing but the version (WOPI, say).
                session_version: row.session_version.saturating_add(1),
                created_at: row.created_at,
                updated_at: row.updated_at,
            });
        }
    }
    propose_names(
        import.policy,
        &judge.usernames,
        &mut judge.refused,
        &judge.name_fixes,
    );
    judge
        .refused
        .sort_by_key(|refusal| (refusal.account, refusal.field));
    Judged {
        report: ImportReport {
            accounts: u64::try_from(rows.len()).unwrap_or(u64::MAX),
            refused: judge.refused,
            unverified,
        },
        accounts,
    }
}

/// A refusal without a proposal.
fn refusal(
    account: AccountId,
    field: ImportField,
    stored: Option<&str>,
    problem: ImportProblem,
) -> ImportRefusal {
    ImportRefusal {
        account,
        field,
        stored: stored.unwrap_or_default().to_owned(),
        problem,
        proposed: None,
    }
}

/// The stored hash, `None` when empty: no password signs in with one.
fn stored_hash(row: &SourceRow) -> Option<String> {
    row.password_hash.clone().filter(|hash| !hash.is_empty())
}

/// The canonical username of `stored` under `policy`.
pub(super) fn username(
    policy: UsernamePolicy,
    stored: Option<&str>,
) -> Result<Username, ImportProblem> {
    policy
        .parse(stored.unwrap_or_default())
        .map_err(|error| ImportProblem::Unparsable(error.kind()))
}

/// The canonical address of `stored`.
pub(super) fn email(stored: Option<&str>) -> Result<NormalizedEmail, ImportProblem> {
    NormalizedEmail::parse(stored.unwrap_or_default())
        .map_err(|error| ImportProblem::Unparsable(error.kind()))
}

/// A stored public id: a version 4 UUID in 32 lowercase hexadecimal digits.
pub(super) fn public_id(stored: &str) -> Option<AccountPublicId> {
    let lowercase_hex = stored.len() == 32
        && stored
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !lowercase_hex {
        return None;
    }
    uuid::Uuid::try_parse(stored)
        .ok()
        .and_then(|uuid| AccountPublicId::try_from(uuid).ok())
}

/// Proposes a free name for each refused username: derived from the stored one (or from the id
/// when nothing of it is usable), with a numeric suffix while taken. A name proposed once is not
/// proposed again.
fn propose_names(
    policy: UsernamePolicy,
    taken: &BTreeMap<String, AccountId>,
    refused: &mut [ImportRefusal],
    name_fixes: &[usize],
) {
    let mut proposed: BTreeSet<String> = BTreeSet::new();
    for &index in name_fixes {
        let Some(refusal) = refused.get_mut(index) else {
            continue;
        };
        let base = policy
            .derive(&refusal.stored)
            .or_else(|| policy.derive(&format!("user{}", refusal.account)));
        let free = |name: &Username| {
            !taken.contains_key(name.as_str()) && !proposed.contains(name.as_str())
        };
        let name = base.and_then(|base| {
            if free(&base) {
                return Some(base);
            }
            (2..SUFFIX_ATTEMPTS)
                .filter_map(|suffix| policy.with_suffix(&base, &suffix.to_string()))
                .find(|name| free(name))
        });
        if let Some(name) = name {
            proposed.insert(name.as_str().to_owned());
            refusal.proposed = Some(AccountFix::Username(name.into_string()));
        }
    }
}
