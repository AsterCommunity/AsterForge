//! Administration (design §3.7): every administrative change of an account, under the
//! administrator's lock, with the product's say ([`AccountHooks::may_administer_in`]), the
//! session version, the reset links, the notices and the audit: [`AccountFlows::administer_in`].

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;

use super::deliver::fresh_key;
use super::error::FlowError;
use super::hooks::{
    AccountEvent, AccountHooks, AddressNotice, AuditedAccount, FlowAudit, FlowMail, NoticeMail,
};
use super::policy::{EMAIL_CHANGE, PASSWORD_RESET};
use super::steps::{AdminSteps, ClaimMethod, StepEvent};
use super::{AccountFlows, Inner, SecondFactors};
use crate::accounts::{Account, AccountStatus, AddressWrite, AdminHeld, EmailStanding, Renamed};
use crate::credentials::NewPasswordHash;
use crate::stage::{Flow, Identity, Mfa, Provider, Token};
use crate::verification::VerificationSubject;
use aster_forge_utils::idempotency_key::IdempotencyKey;

/// An administrative change of an account, for [`AccountFlows::administer_in`]. Exhaustive: the
/// product's `may_administer_in` matches every change, so a new one is a compile error there, not
/// a change it allows unread.
#[derive(Clone, Copy, Debug)]
pub enum AdminChange<'a> {
    /// A password change is due: the account is signed out everywhere (its session version
    /// moves), its next sessions are restricted to the change (`Restriction::MustChangePassword`;
    /// `PasswordChangeProof` takes them, nothing else does), and a launcher gets no bearer
    /// session.
    RequirePasswordChange,
    /// A temporary password the administrator chose, hashed outside the lock by the product's
    /// verifier ([`CredentialVerifier::hash_new_password`](crate::credentials::CredentialVerifier::hash_new_password),
    /// within the password limit a sign-in checks, so the account can't be locked by an over-long
    /// one): set, a password change due, signed out everywhere, every
    /// outstanding reset link ended, and the "password changed" notice mailed. An account awaiting
    /// a claim becomes assumed. [`OtherWaysIn::Remove`] also removes what gives access without
    /// a sign-in. A disabled account is refused.
    TemporaryPassword(&'a NewPasswordHash, OtherWaysIn),
    /// Enabled or disabled: the session version moves; disabling ends every outstanding reset
    /// link. Already in that status: nothing to do.
    Status(AccountStatus),
    /// "Sign out everywhere": the session version moves.
    EndSessions,
    /// An account awaiting activation becomes assumed (an administrator waives the proof of the
    /// address) and leaves its registration window. Any other: nothing to do.
    Activate,
    /// The account's second factors are removed (its TOTP secret, an enrolment, its recovery
    /// codes), the session version moves and a notice is mailed. None: nothing to do.
    RemoveSecondFactor,
    /// Another username, claimed exactly as a registration claims one: a name another account
    /// (live or deleted) has, or a registration holds, is taken. An account awaiting activation
    /// is not renamed (its name is held for its registration window): activate it first.
    Rename(&'a Username),
    /// Another address, claimed by a locking read (another live account's is
    /// [`AdminOutcome::EmailTaken`]): assumed (an administrator can waive the proof, not supply
    /// it; an account awaiting activation or a claim keeps that standing), nothing pending, every
    /// session ended, the reset and email-change links ended, a notice to the former address
    /// ([`FlowMail::EmailChanged`]).
    Email(&'a NormalizedEmail),
    /// "Reset sign-in" (design §2.7): everything that gives access goes (the password, the second
    /// factors, the sessions, the reset and email-change links, and through
    /// [`AccountHooks::remove_credentials_in`] the product's credentials and linked identities),
    /// and the account awaits a claim by the method, its preparation written by the flows'
    /// [`AdminSteps`] under the provider's exclusive lock (unworkable:
    /// [`FlowError::ClaimUnworkable`], rolled back). Alone in its batch; refused for a disabled
    /// account and for oneself. No mail: the account has no way in to read it from.
    ResetSignIn(ClaimMethod<'a>),
}

/// With [`AdminChange::TemporaryPassword`]: whether the account keeps the other ways in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtherWaysIn {
    /// Passkeys, app passwords, linked logins stay.
    Keep,
    /// Removed, as on the reset of an unproven account
    /// ([`AccountHooks::remove_credentials_in`]); second factors stay.
    Remove,
}

/// Which administrative change, for the audit ([`AccountEvent::Administered`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminAction {
    /// [`AdminChange::ResetSignIn`].
    ResetSignIn,
    /// [`AdminChange::RequirePasswordChange`].
    RequirePasswordChange,
    /// [`AdminChange::TemporaryPassword`].
    TemporaryPassword,
    /// [`AdminChange::Status`] to active.
    Enable,
    /// [`AdminChange::Status`] to disabled.
    Disable,
    /// [`AdminChange::EndSessions`].
    EndSessions,
    /// [`AdminChange::Activate`].
    Activate,
    /// [`AdminChange::RemoveSecondFactor`].
    RemoveSecondFactor,
    /// [`AdminChange::Rename`].
    Rename,
    /// [`AdminChange::Email`].
    Email,
    /// The account's deletion ([`AccountFlows::delete_account_in`]).
    Delete,
    /// The release of a deleted account's name ([`AccountFlows::release_deleted_name_in`]).
    ReleaseName,
}

impl AdminAction {
    /// A stable `snake_case` name for logs, metrics labels and audit actions.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResetSignIn => "admin_sign_in_reset",
            Self::RequirePasswordChange => "admin_password_change_required",
            Self::TemporaryPassword => "admin_temporary_password_set",
            Self::Enable => "admin_enabled",
            Self::Disable => "admin_disabled",
            Self::EndSessions => "admin_sessions_ended",
            Self::Activate => "admin_activated",
            Self::RemoveSecondFactor => "admin_second_factor_removed",
            Self::Rename => "admin_renamed",
            Self::Email => "admin_email_changed",
            Self::Delete => "admin_deleted",
            Self::ReleaseName => "admin_name_released",
        }
    }

    /// The name of its refusal ([`AccountEvent::AdministrationRefused`]).
    #[must_use]
    pub const fn refused_as_str(self) -> &'static str {
        match self {
            Self::ResetSignIn => "admin_sign_in_reset_refused",
            Self::RequirePasswordChange => "admin_password_change_required_refused",
            Self::TemporaryPassword => "admin_temporary_password_set_refused",
            Self::Enable => "admin_enabled_refused",
            Self::Disable => "admin_disabled_refused",
            Self::EndSessions => "admin_sessions_ended_refused",
            Self::Activate => "admin_activated_refused",
            Self::RemoveSecondFactor => "admin_second_factor_removed_refused",
            Self::Rename => "admin_renamed_refused",
            Self::Email => "admin_email_changed_refused",
            Self::Delete => "admin_deleted_refused",
            Self::ReleaseName => "admin_name_released_refused",
        }
    }

    /// Every action, for exhaustive lists (metrics labels, a product's audit filter).
    pub const ALL: [Self; 12] = [
        Self::ResetSignIn,
        Self::RequirePasswordChange,
        Self::TemporaryPassword,
        Self::Enable,
        Self::Disable,
        Self::EndSessions,
        Self::Activate,
        Self::RemoveSecondFactor,
        Self::Rename,
        Self::Email,
        Self::Delete,
        Self::ReleaseName,
    ];
}

impl AdminChange<'_> {
    /// The change's action.
    #[must_use]
    pub const fn action(&self) -> AdminAction {
        match self {
            Self::RequirePasswordChange => AdminAction::RequirePasswordChange,
            Self::TemporaryPassword(..) => AdminAction::TemporaryPassword,
            Self::Status(AccountStatus::Active) => AdminAction::Enable,
            Self::Status(AccountStatus::Disabled) => AdminAction::Disable,
            Self::EndSessions => AdminAction::EndSessions,
            Self::Activate => AdminAction::Activate,
            Self::RemoveSecondFactor => AdminAction::RemoveSecondFactor,
            Self::Rename(_) => AdminAction::Rename,
            Self::Email(_) => AdminAction::Email,
            Self::ResetSignIn(_) => AdminAction::ResetSignIn,
        }
    }
}

/// What [`AccountFlows::administer_in`] did, for the whole batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum AdminOutcome {
    /// At least one change was written; [`Administered::done`] lists them, each audited
    /// ([`AccountEvent::Administered`]).
    Done,
    /// Every change finds the account so already (or nothing to remove): nothing was written.
    NothingToDo,
    /// A [`AdminChange::Rename`]'s name is taken. Nothing was written.
    UsernameTaken,
    /// A [`AdminChange::Email`]'s address is another live account's. Nothing was written.
    EmailTaken,
    /// A [`AdminChange::Rename`] of an account awaiting activation inside its window: activate it
    /// first (in the same batch, say). Nothing was written.
    AwaitsActivation,
    /// Refused: the product's `may_administer_in` declined a change, or the account takes no
    /// such change (a temporary password for an account that stays disabled). Each refused
    /// change is audited ([`AccountEvent::AdministrationRefused`]); nothing else was written.
    Refused,
}

impl AdminOutcome {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::NothingToDo => "nothing_to_do",
            Self::UsernameTaken => "username_taken",
            Self::EmailTaken => "email_taken",
            Self::AwaitsActivation => "awaits_activation",
            Self::Refused => "refused",
        }
    }
}

/// A batch of administrative changes made in the product's transaction: the lock, moved to the
/// last stage of the lock order, for the product's own writes in the same transaction (its role
/// or quota columns, written only when [`Self::outcome`] lets them), and what was done.
#[derive(Debug)]
#[must_use = "the accounts stay locked until the transaction ends"]
pub struct Administered<'t> {
    held: AdminHeld<'t, Identity>,
    outcome: AdminOutcome,
    done: Vec<AdminAction>,
    mailed: bool,
}

impl<'t> Administered<'t> {
    /// The lock, at the last stage of the lock order, with the target as written.
    #[must_use = "the lock is for reading the target as written"]
    pub const fn held(&self) -> &AdminHeld<'t, Identity> {
        &self.held
    }

    /// The lock, for the product's writes. Write the product's own columns only when the batch
    /// was not refused ([`Self::outcome`]): a refusal must write nothing.
    pub fn into_held(self) -> AdminHeld<'t, Identity> {
        self.held
    }

    /// What the batch did.
    pub const fn outcome(&self) -> AdminOutcome {
        self.outcome
    }

    /// The changes written, in the order they were applied.
    #[must_use]
    pub fn done(&self) -> &[AdminAction] {
        &self.done
    }

    /// Whether a notice went to the outbox: after the transaction commits, notify the outbox
    /// consumer's wakeup (the one `AccountFlows::new` took), so it goes out at once.
    #[must_use]
    pub const fn mailed(&self) -> bool {
        self.mailed
    }
}

/// The order a batch is applied in, whatever order the product gave: the status and the
/// activation first (the checks of the later changes read the account as they leave it), then
/// the name, the address, the password, the second factors and the sessions.
const fn rank(change: &AdminChange<'_>) -> u8 {
    match change {
        AdminChange::Status(_) => 0,
        AdminChange::Activate => 1,
        AdminChange::Rename(_) => 2,
        AdminChange::Email(_) => 3,
        AdminChange::TemporaryPassword(..) => 4,
        AdminChange::RequirePasswordChange => 5,
        AdminChange::RemoveSecondFactor => 6,
        AdminChange::EndSessions => 7,
        AdminChange::ResetSignIn(_) => 8,
    }
}

/// Refuses a batch that names one kind of change twice, a temporary password together with
/// disabling (it is refused for a disabled account), or a reset of the sign-in with anything.
fn check_batch<E>(changes: &[AdminChange<'_>]) -> Result<(), FlowError<E>> {
    if changes.len() > 1
        && changes
            .iter()
            .any(|change| matches!(change, AdminChange::ResetSignIn(_)))
    {
        return Err(FlowError::ConflictingChanges);
    }
    for (index, change) in changes.iter().enumerate() {
        if changes[..index]
            .iter()
            .any(|earlier| rank(earlier) == rank(change))
        {
            return Err(FlowError::ConflictingChanges);
        }
    }
    let disables = changes
        .iter()
        .any(|change| matches!(change, AdminChange::Status(AccountStatus::Disabled)));
    let temporary = changes
        .iter()
        .any(|change| matches!(change, AdminChange::TemporaryPassword(..)));
    if disables && temporary {
        return Err(FlowError::ConflictingChanges);
    }
    Ok(())
}

/// The notice a change mails.
#[derive(Clone, Copy)]
enum Notice {
    PasswordChanged,
    SecondFactorRemoved,
    /// To the former address.
    EmailChanged,
}

impl Notice {
    /// The notice's mail: to `account`'s address, or for [`Self::EmailChanged`] to `former`, the
    /// address the account had before the batch.
    const fn mail<'a>(
        self,
        account: &'a Account,
        former: &'a str,
        key: &'a IdempotencyKey,
    ) -> FlowMail<'a> {
        match self {
            Self::PasswordChanged => FlowMail::PasswordChanged(NoticeMail { account, key }),
            Self::SecondFactorRemoved => FlowMail::SecondFactorRemoved(NoticeMail { account, key }),
            Self::EmailChanged => FlowMail::EmailChanged(AddressNotice {
                account,
                to: former,
                key,
            }),
        }
    }

    const fn of(change: &AdminChange<'_>) -> Option<Self> {
        match change {
            AdminChange::TemporaryPassword(..) => Some(Self::PasswordChanged),
            AdminChange::RemoveSecondFactor => Some(Self::SecondFactorRemoved),
            AdminChange::Email(_) => Some(Self::EmailChanged),
            _ => None,
        }
    }
}

/// How the checks before any write judged a batch.
enum Checked<'c, 'a> {
    /// Write these changes, in this order.
    Write(Vec<&'c AdminChange<'a>>),
    /// Nothing is written: this is the batch's answer (a refused change named for its audit).
    Stop(AdminOutcome, Option<AdminAction>),
}

impl<H: AccountHooks, S: AdminSteps<H>> AccountFlows<H, S> {
    /// Makes `changes` to the account `held` locks (`AccountStore::lock_for_admin`, with the
    /// recency the product asks for: `Recent` for a temporary password, say), all or nothing, in
    /// the product's transaction, which the product commits (design §3.7, 47 2026-12-10):
    ///
    /// 1. A batch that names one kind of change twice, or disables together with a temporary
    ///    password, is refused before anything: [`FlowError::ConflictingChanges`].
    /// 2. The product's [`AccountHooks::may_administer_in`] decides each change, under the locks.
    ///    One `false` refuses the batch: each refused change is audited
    ///    ([`AccountEvent::AdministrationRefused`]), nothing else is written.
    /// 3. Every check before any write, in the canonical order (status, activation, name,
    ///    password, second factors, sessions), each reading the account as the earlier changes
    ///    leave it: a temporary password for an account that stays disabled is refused (audited),
    ///    a taken name or one of an account awaiting activation answers so; nothing is written.
    ///    A change that finds the account so already is skipped.
    /// 4. The writes in that order: the target's row, the second factors, the session version
    ///    once, the reset links, the credentials ([`OtherWaysIn::Remove`]), in the lock order.
    /// 5. Each written change's notice and audit ([`AccountEvent::Administered`], with the
    ///    actor), each under its own key.
    ///
    /// Returns the lock at the last stage, for the product's own writes in the same transaction.
    /// After the commit, notify the outbox consumer if [`Administered::mailed`].
    ///
    /// # Errors
    ///
    /// [`FlowError::ConflictingChanges`], a store's or a hook's error; return it from the
    /// transaction so it rolls back.
    pub async fn administer_in<'t>(
        &self,
        mut held: AdminHeld<'t>,
        changes: &[AdminChange<'_>],
        context: &H::Context,
    ) -> Result<Administered<'t>, FlowError<H::Error>> {
        let inner = &self.inner;
        check_batch(changes)?;
        let mut refused = Vec::new();
        for change in changes {
            if !inner
                .hooks
                .may_administer_in(held.auth(), held.actor(), held.target(), change)
                .await
                .map_err(FlowError::Hook)?
            {
                refused.push(change.action());
            }
        }
        if !refused.is_empty() {
            return inner.refuse_administration(held, &refused, context).await;
        }
        let ordered = match inner.check_in(&held, changes).await? {
            Checked::Write(ordered) => ordered,
            Checked::Stop(AdminOutcome::Refused, refused) => {
                return inner
                    .refuse_administration(held, refused.as_slice(), context)
                    .await;
            }
            Checked::Stop(outcome, _) => {
                return Ok(Administered {
                    held: held.advance(),
                    outcome,
                    done: Vec::new(),
                    mailed: false,
                });
            }
        };
        let former = held.target().email().to_owned();
        for change in &ordered {
            inner.write_target_in(&mut held, change).await?;
        }
        inner
            .finish_in(held, ordered, &former, &*self.steps, context)
            .await
    }
}

/// What [`AccountFlows::recover_in`] also removes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    /// The second factors too (`--remove-second-factor`).
    pub remove_second_factor: bool,
    /// Every other way in too (`--remove-other-ways-in`): [`OtherWaysIn::Remove`].
    pub remove_other_ways_in: bool,
}

impl<H: AccountHooks, S: AdminSteps<H>> AccountFlows<H, S> {
    /// The offline recovery of a locked-out account (`accounts recover <username>`, design
    /// §2.10), on the lock of [`Actor::Offline`](crate::sessions::Actor::Offline): enabled,
    /// activated, the temporary password `hash` with a change due (an account awaiting a claim
    /// becomes assumed, its preparation removed by the flows' steps), and what `recovery` asks for
    /// removed, in one batch of [`Self::administer_in`]. Turning password sign-in on is the
    /// product's configuration.
    ///
    /// # Errors
    ///
    /// As [`Self::administer_in`].
    pub async fn recover_in<'t>(
        &self,
        held: AdminHeld<'t>,
        hash: &NewPasswordHash,
        recovery: Recovery,
        context: &H::Context,
    ) -> Result<Administered<'t>, FlowError<H::Error>> {
        let ways = if recovery.remove_other_ways_in {
            OtherWaysIn::Remove
        } else {
            OtherWaysIn::Keep
        };
        let mut changes = vec![
            AdminChange::Status(AccountStatus::Active),
            AdminChange::Activate,
            AdminChange::TemporaryPassword(hash, ways),
        ];
        if recovery.remove_second_factor {
            changes.push(AdminChange::RemoveSecondFactor);
        }
        self.administer_in(held, &changes, context).await
    }
}

impl<H: AccountHooks> Inner<H> {
    /// The checks before any write, in the canonical order, on the account as the earlier
    /// changes of the batch leave it.
    async fn check_in<'c, 'a>(
        &self,
        held: &AdminHeld<'_>,
        changes: &'c [AdminChange<'a>],
    ) -> Result<Checked<'c, 'a>, FlowError<H::Error>> {
        let mut ordered: Vec<&AdminChange<'_>> = changes.iter().collect();
        ordered.sort_by_key(|change| rank(change));
        let target = held.target();
        let mut status = target.status();
        let mut pending = matches!(target.standing(), EmailStanding::AwaitingActivation)
            && target.registration_expires_at().is_some();
        let mut awaiting = matches!(target.standing(), EmailStanding::AwaitingActivation);
        let mut write = Vec::with_capacity(ordered.len());
        for change in ordered {
            match change {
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
                AdminChange::Rename(username) => {
                    // A registration's name is held until its window ends; moving the hold would
                    // wait on the removal's hold lock while holding the account (the removal locks
                    // them the other way round).
                    if pending {
                        return Ok(Checked::Stop(AdminOutcome::AwaitsActivation, None));
                    }
                    match self.accounts.claim_name_in(held, username).await? {
                        Renamed::Done => {}
                        Renamed::Same => continue,
                        Renamed::Taken => {
                            return Ok(Checked::Stop(AdminOutcome::UsernameTaken, None));
                        }
                    }
                }
                AdminChange::Email(address) => {
                    if held.target().email() == address.as_str() {
                        continue;
                    }
                    if self.accounts.address_taken_in(held, address).await? {
                        return Ok(Checked::Stop(AdminOutcome::EmailTaken, None));
                    }
                }
                AdminChange::TemporaryPassword(..) => {
                    if status == AccountStatus::Disabled {
                        return Ok(Checked::Stop(
                            AdminOutcome::Refused,
                            Some(AdminAction::TemporaryPassword),
                        ));
                    }
                }
                AdminChange::ResetSignIn(_) => {
                    if status == AccountStatus::Disabled || held.actor() == Some(target.id()) {
                        return Ok(Checked::Stop(
                            AdminOutcome::Refused,
                            Some(AdminAction::ResetSignIn),
                        ));
                    }
                }
                AdminChange::RequirePasswordChange
                | AdminChange::RemoveSecondFactor
                | AdminChange::EndSessions => {}
            }
            write.push(change);
        }
        Ok(if write.is_empty() {
            Checked::Stop(AdminOutcome::NothingToDo, None)
        } else {
            Checked::Write(write)
        })
    }

    /// The account-stage write of `change`, if it has one.
    async fn write_target_in(
        &self,
        held: &mut AdminHeld<'_>,
        change: &AdminChange<'_>,
    ) -> Result<(), FlowError<H::Error>> {
        let accounts = &self.accounts;
        match change {
            AdminChange::RequirePasswordChange => accounts.require_password_change_in(held).await?,
            AdminChange::TemporaryPassword(hash, _) => {
                accounts
                    .set_temporary_password_in(held, hash.hash())
                    .await?;
            }
            AdminChange::Status(to) => accounts.set_status_in(held, *to).await?,
            AdminChange::Activate => accounts.activate_in(held).await?,
            AdminChange::Rename(username) => accounts.rename_in(held, username).await?,
            AdminChange::Email(address) => {
                if accounts.set_email_in(held, address, false).await? == AddressWrite::Taken {
                    return Err(FlowError::AddressTakenMeanwhile);
                }
            }
            AdminChange::ResetSignIn(_) => accounts.reset_sign_in_in(held).await?,
            AdminChange::EndSessions | AdminChange::RemoveSecondFactor => {}
        }
        Ok(())
    }

    /// What follows the account-stage writes, in the lock order: the second factors, the session
    /// version once, the reset links, the credentials, then each written change's notice and
    /// audit.
    async fn finish_in<'t>(
        &self,
        held: AdminHeld<'t>,
        mut written: Vec<&AdminChange<'_>>,
        former: &str,
        steps: &impl AdminSteps<H>,
        context: &H::Context,
    ) -> Result<Administered<'t>, FlowError<H::Error>> {
        let events = step_events(&written);
        let flow: AdminHeld<'t, Flow> = held.advance();
        for event in &events {
            steps.at_flow(flow.auth(), flow.target(), *event).await?;
        }
        let mut mfa: AdminHeld<'t, Mfa> = flow.advance();
        let reset = events
            .iter()
            .find(|event| matches!(event, StepEvent::ResetSignIn(_)))
            .copied();
        if reset.is_some() {
            self.remove_second_factors_in(&mut mfa).await?;
        }
        if written
            .iter()
            .any(|change| matches!(change, AdminChange::RemoveSecondFactor))
            && !self.remove_second_factors_in(&mut mfa).await?
        {
            written.retain(|change| !matches!(change, AdminChange::RemoveSecondFactor));
            if written.is_empty() {
                return Ok(Administered {
                    held: mfa.advance(),
                    outcome: AdminOutcome::NothingToDo,
                    done: Vec::new(),
                    mailed: false,
                });
            }
        }
        if written
            .iter()
            .any(|change| !matches!(change, AdminChange::Activate | AdminChange::Rename(_)))
        {
            self.accounts.bump_session_version(&mut mfa).await?;
        }
        let token: AdminHeld<'t, Token> = mfa.advance();
        self.revoke_links_in(&token, &written).await?;
        let provider: AdminHeld<'t, Provider> = token.advance();
        if let Some(event) = reset
            && !steps
                .at_provider(provider.auth(), provider.target(), event)
                .await?
        {
            return Err(FlowError::ClaimUnworkable);
        }
        let identity: AdminHeld<'t, Identity> = provider.advance();
        if written.iter().any(|change| {
            matches!(
                change,
                AdminChange::TemporaryPassword(_, OtherWaysIn::Remove)
                    | AdminChange::ResetSignIn(_)
            )
        }) {
            self.hooks
                .remove_credentials_in(identity.auth(), identity.target())
                .await
                .map_err(FlowError::Hook)?;
        }
        let mut mailed = false;
        let mut done = Vec::with_capacity(written.len());
        for change in written {
            let action = change.action();
            let key = fresh_key(action.as_str())?;
            if let Some(notice) = Notice::of(change) {
                let mail = notice.mail(identity.target(), former, &key);
                self.queue_mail_in(identity.auth(), &mail, context).await?;
                mailed = true;
            }
            self.audit_in(
                identity.auth(),
                &FlowAudit {
                    event: AccountEvent::Administered(action),
                    account: AuditedAccount::Live(identity.target()),
                    actor: identity.actor(),
                    repeat: false,
                    key: &key,
                },
                context,
            )
            .await?;
            done.push(action);
        }
        Ok(Administered {
            held: identity,
            outcome: AdminOutcome::Done,
            done,
            mailed,
        })
    }

    /// The links a written batch ends: the reset links (a temporary password, disabling, a new
    /// address, a reset of the sign-in), and the email-change link (a new address, a reset of the
    /// sign-in, which clears the pending address with it).
    async fn revoke_links_in(
        &self,
        token: &AdminHeld<'_, Token>,
        written: &[&AdminChange<'_>],
    ) -> Result<(), FlowError<H::Error>> {
        if written.iter().any(|change| {
            matches!(
                change,
                AdminChange::TemporaryPassword(..)
                    | AdminChange::Status(AccountStatus::Disabled)
                    | AdminChange::Email(_)
                    | AdminChange::ResetSignIn(_)
            )
        }) {
            let subject = VerificationSubject::account_of(token.auth())?;
            self.tokens
                .revoke_in(token.auth(), &PASSWORD_RESET, &subject)
                .await?;
        }
        // A new address: the pending change was cleared with it, its link goes too.
        if written
            .iter()
            .any(|change| matches!(change, AdminChange::Email(_) | AdminChange::ResetSignIn(_)))
        {
            let subject = VerificationSubject::account_of(token.auth())?;
            self.tokens
                .revoke_in(token.auth(), &EMAIL_CHANGE, &subject)
                .await?;
        }
        Ok(())
    }

    /// Removes the target's second factors, if the product has Forge's: whether any was there.
    #[cfg(feature = "mfa")]
    pub(super) async fn remove_second_factors_in(
        &self,
        held: &mut AdminHeld<'_, Mfa>,
    ) -> Result<bool, FlowError<H::Error>> {
        match &self.second_factors {
            SecondFactors::Mfa(store) => {
                let removed = store.delete_account_in(held.auth()).await?;
                Ok(removed.totp_factor || removed.recovery_codes > 0)
            }
            SecondFactors::None(_) => Ok(false),
        }
    }

    /// Without feature `mfa` the product has no second factors ([`SecondFactors::None`]): there
    /// is nothing to remove.
    #[cfg(not(feature = "mfa"))]
    pub(super) fn remove_second_factors_in(
        &self,
        _held: &mut AdminHeld<'_, Mfa>,
    ) -> impl Future<Output = Result<bool, FlowError<H::Error>>> {
        let SecondFactors::None(_) = &self.second_factors;
        std::future::ready(Ok(false))
    }

    /// Records each refused change, with nothing else written.
    async fn refuse_administration<'t>(
        &self,
        held: AdminHeld<'t>,
        refused: &[AdminAction],
        context: &H::Context,
    ) -> Result<Administered<'t>, FlowError<H::Error>> {
        let held: AdminHeld<'t, Identity> = held.advance();
        for &action in refused {
            self.audit_admin_in(
                held.auth(),
                AccountEvent::AdministrationRefused(action),
                AuditedAccount::Live(held.target()),
                held.actor(),
                context,
            )
            .await?;
        }
        Ok(Administered {
            held,
            outcome: AdminOutcome::Refused,
            done: Vec::new(),
            mailed: false,
        })
    }

    /// Audits an administrative event `event` of `account` by `actor`, under its own key.
    pub(super) async fn audit_admin_in<S>(
        &self,
        auth: &crate::AuthTxn<'_, S>,
        event: AccountEvent,
        account: AuditedAccount<'_>,
        actor: Option<crate::AccountId>,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let key = fresh_key(event.as_str())?;
        self.audit_in(
            auth,
            &FlowAudit {
                event,
                account,
                actor,
                repeat: false,
                key: &key,
            },
            context,
        )
        .await
    }
}

/// The steps a written batch asks of the [`AdminSteps`]: a reset of the sign-in writes the
/// preparation, a temporary password removes it, a new address removes one by authority.
fn step_events<'a>(written: &[&AdminChange<'a>]) -> Vec<StepEvent<'a>> {
    written
        .iter()
        .filter_map(|change| match change {
            AdminChange::ResetSignIn(method) => Some(StepEvent::ResetSignIn(*method)),
            AdminChange::TemporaryPassword(..) => Some(StepEvent::PasswordSet),
            AdminChange::Email(_) => Some(StepEvent::EmailChanged),
            _ => None,
        })
        .collect()
}
