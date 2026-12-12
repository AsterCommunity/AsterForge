//! One deferred request, in one transaction: the account under its lock, the product's profile
//! and admission, the allowance, the link, the mail and the audit, all within
//! the policy's [`DeliveryDeadline`](super::DeliveryDeadline).

use crate::accounts::lifecycle::{AccountEvent, Permission};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use aster_forge_audit::{AuditLogCreate, AuditLogCreateOutcome};
use aster_forge_db::DbError;
use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
use aster_forge_mail::{MailOutboxCreate, MailOutboxCreateOutcome};
use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::login::LoginIdentifier;
use rand::RngExt as _;

use super::Inner;
use super::error::FlowError;
use super::hooks::{
    AccountHooks, AuditedAccount, FlowAudit, FlowMail, LinkMail, MailFlow, NoticeMail,
};
use super::policy::{FlowPolicy, MailPolicy, purpose};
use super::queue::{Request, Target};
use crate::accounts::{
    Account, AccountLock, AccountStatus, AccountStore, AccountStoreError, EmailStanding, Held,
};
use crate::stage::{Cooldown, NoAccount, Open, Token};
use crate::verification::{
    AllowanceDecision, CooldownSubject, Lifetime, VerificationSubject, VerificationTarget,
};
use crate::{AccountId, AuthConnection, AuthTxn};

/// The idempotency key of one delivery's outbox and audit rows, or of one event's audit row: the
/// flow's or the event's name and 128 random bits, so a link mailed again is a mail and an entry
/// of its own. A deadlock retry draws a new one: the rolled-back attempt left no row. A commit
/// whose outcome is lost is not retried. This departs on purpose from
/// `MailOutboxCreate::idempotency_key`'s advice (a key derived from the action): a derived key
/// would collide on a link mailed again. The prefix, a `snake_case` name and 32 hex digits always
/// make a valid key; an error would end the transaction.
pub(super) fn fresh_key(name: &str) -> Result<IdempotencyKey, IdempotencyKeyError> {
    let mut bytes = [0_u8; 16];
    rand::rng().fill(&mut bytes[..]);
    IdempotencyKey::parse(&format!(
        "aster-forge-auth:{name}:{}",
        data_encoding::HEXLOWER.encode(&bytes)
    ))
}

/// Where a delivery is, for the WARN of one past its deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Stage {
    /// Waiting for a connection and its `BEGIN`.
    Begin,
    /// A retryable failure: the retry's backoff and the next `BEGIN`.
    Retry,
    Lock,
    Profile,
    Admission,
    Allowance,
    Link,
    Mail,
    Audit,
    Commit,
}

impl Stage {
    const ALL: [Self; 10] = [
        Self::Begin,
        Self::Retry,
        Self::Lock,
        Self::Profile,
        Self::Admission,
        Self::Allowance,
        Self::Link,
        Self::Mail,
        Self::Audit,
        Self::Commit,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Begin => "begin",
            Self::Retry => "retry",
            Self::Lock => "lock",
            Self::Profile => "profile",
            Self::Admission => "admission",
            Self::Allowance => "allowance",
            Self::Link => "link",
            Self::Mail => "mail",
            Self::Audit => "audit",
            Self::Commit => "commit",
        }
    }
}

/// The stage a delivery reached, shared with the deadline that may cut it.
pub(super) struct Progress(AtomicU8);

impl Progress {
    const fn new() -> Self {
        Self(AtomicU8::new(Stage::Begin as u8))
    }

    fn reach(&self, stage: Stage) {
        self.0.store(stage as u8, Ordering::Relaxed);
    }

    fn stage(&self) -> Stage {
        Stage::ALL
            .get(usize::from(self.0.load(Ordering::Relaxed)))
            .copied()
            .unwrap_or(Stage::Begin)
    }
}

/// Why a request was dropped.
enum Dropped<E> {
    Failed(FlowError<E>),
    /// Past its deadline, at this stage: the statement in flight cancelled on the server and the
    /// delivery rolled back (at `commit`, the commit may have landed).
    PastDeadline {
        stage: Stage,
        deadline: Duration,
    },
}

impl<E> From<FlowError<E>> for Dropped<E> {
    fn from(error: FlowError<E>) -> Self {
        Self::Failed(error)
    }
}

/// How a request ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The link was mailed: the live one again, or a new one.
    Mailed { repeat: bool },
    /// No live account has the identifier (now).
    Unknown,
    /// The account's state does not take this flow (disabled, already active).
    NotEligible,
    /// The product has no profile row for it.
    NoProfile,
    /// The product does not admit the flow for it.
    NotAdmitted,
    /// Its allowance is used up.
    AllowanceUsedUp,
    /// The policy no longer takes the flow (password sign-in was switched off since it was
    /// queued).
    Disabled,
}

impl Outcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Mailed { repeat: false } => "mailed_new",
            Self::Mailed { repeat: true } => "mailed_again",
            Self::Unknown => "unknown",
            Self::NotEligible => "not_eligible",
            Self::NoProfile => "no_profile",
            Self::NotAdmitted => "not_admitted",
            Self::AllowanceUsedUp => "allowance_used_up",
            Self::Disabled => "disabled",
        }
    }
}

/// Whether an account in this state takes `flow`: a reset for an account awaiting activation,
/// unproven or proven; an activation mail for one awaiting activation; the taken-address notice
/// for any live account (its owner should know, whatever the account's state). A reset or an
/// activation is never for a disabled account, and no flow is for an
/// account whose registration window has passed (judged apart, before and under the lock).
pub(super) fn eligible(flow: MailFlow, account: &Account) -> bool {
    match flow {
        MailFlow::AddressTaken => true,
        MailFlow::PasswordReset => account.status() == AccountStatus::Active,
        MailFlow::Activation => {
            account.status() == AccountStatus::Active
                && matches!(account.standing(), EmailStanding::AwaitingActivation)
        }
        // Mailed in the request's own transaction, never queued.
        MailFlow::EmailChange => false,
    }
}

/// Whether `account` still has the identifier the request named (it may have changed since the
/// lookup).
fn still_named(identifier: &LoginIdentifier, account: &Account) -> bool {
    match identifier {
        LoginIdentifier::Email(email) => account.email() == email.as_str(),
        LoginIdentifier::Username(username) => account.username() == username.as_str(),
    }
}

impl<H: AccountHooks> Inner<H> {
    /// The product's admission of the account `held` locks for `flow`
    /// ([`Need::Admits`](crate::accounts::lifecycle::Need::Admits)): its profile locked
    /// (`lock_profile_in`; none refuses), then `admits_in`.
    pub(super) async fn admission_in(
        &self,
        held: &Held<'_>,
        flow: MailFlow,
    ) -> Result<Permission, FlowError<H::Error>> {
        let (txn, account) = (held.auth().transaction(), held.account());
        let Some(profile) = self
            .hooks
            .lock_profile_in(txn, account)
            .await
            .map_err(FlowError::Hook)?
        else {
            return Ok(Permission::Refused);
        };
        let admitted = self
            .hooks
            .admits_in(txn, account, &profile, flow)
            .await
            .map_err(FlowError::Hook)?;
        Ok(if admitted {
            Permission::Allowed
        } else {
            Permission::Refused
        })
    }

    /// Runs `request` to its end, retrying a transaction a deadlock rolled back up to three times,
    /// and logs how it ended. An error drops the request: nothing of it was written.
    pub(super) async fn deliver(&self, request: Request<H::Context>) {
        let flow = request.flow;
        match self.decide(&request).await {
            Ok(outcome) => aster_forge_logging::debug!(
                flow = flow.as_str(),
                outcome = outcome.as_str(),
                "account flow request decided"
            ),
            Err(Dropped::Failed(error)) => aster_forge_logging::warn!(
                flow = flow.as_str(),
                error = &error as &dyn std::error::Error,
                "account flow request dropped"
            ),
            Err(Dropped::PastDeadline { stage, deadline }) => aster_forge_logging::warn!(
                flow = flow.as_str(),
                stage = stage.as_str(),
                deadline_ms = u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
                "account flow request dropped: its delivery passed the deadline and was rolled back"
            ),
        }
    }

    async fn decide(&self, request: &Request<H::Context>) -> Result<Outcome, Dropped<H::Error>> {
        let policy = self.policy();
        if !policy.takes(request.flow) {
            return Ok(Outcome::Disabled);
        }
        // Look up outside, lock first inside.
        let found = match &request.target {
            Target::Account(id) => self
                .accounts
                .find_in(self.db(), *id)
                .await
                .map_err(FlowError::from)?,
            Target::Login(identifier) => self
                .accounts
                .find_any_login_in(self.db(), identifier)
                .await
                .map_err(FlowError::from)?
                .map(|login| login.account().clone()),
        };
        let Some(found) = found else {
            return Ok(Outcome::Unknown);
        };
        // An account past its registration window awaits its removal, which waits for the
        // account's lock: every flow refuses it before the lock (a reset, an activation link, a
        // taken-address notice), so no request for it can hold the removal up. Judged again under
        // the lock below.
        if self
            .accounts
            .window_ended_unlocked(&found)
            .map_err(FlowError::from)?
        {
            return Ok(Outcome::NotEligible);
        }
        let id = found.id();
        let progress = Progress::new();
        // Past it, the runner cancels the statement in flight on the server, so the account's
        // row and the connection are free at once, not when a hook's wait ends.
        let deadline = policy.delivery_deadline();
        let connection = AuthConnection::new(self.db());
        let retry = policy.delivery_retry();
        let delivery = with_transaction_retrying(
            &connection,
            &retry,
            |Attempt { txn, .. }| {
                Box::pin(async {
                    let outcome = self.attempt(txn, id, request, &policy, &progress).await;
                    if outcome.is_ok() {
                        progress.reach(Stage::Commit);
                    }
                    outcome
                })
            },
            |error: &FlowError<H::Error>| {
                let retryable = error.is_retryable(|hook| self.hooks.is_retryable(hook));
                if retryable {
                    progress.reach(Stage::Retry);
                }
                retryable
            },
        );
        let delivered = delivery.await;
        // A mail committed, or may have (a commit whose outcome is unknown: the connection lost
        // at `COMMIT`, or the deadline cutting it): wake the outbox's consumer so it sends it now,
        // not at its next poll. The outbox stays the truth.
        if matches!(&delivered, Ok(Outcome::Mailed { .. }))
            || matches!(&delivered, Err(FlowError::Database(error)) if error.kind() == aster_forge_db::DbErrorKind::OutcomeUnknown)
        {
            self.mail_wakeup.notify();
        }
        match delivered {
            Ok(outcome) => Ok(outcome),
            Err(FlowError::Database(DbError::PastDeadline { .. })) => Err(Dropped::PastDeadline {
                stage: progress.stage(),
                deadline,
            }),
            Err(error) => Err(Dropped::Failed(error)),
        }
    }

    async fn attempt(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        id: AccountId,
        request: &Request<H::Context>,
        policy: &FlowPolicy,
        progress: &Progress,
    ) -> Result<Outcome, FlowError<H::Error>> {
        let flow = request.flow;
        progress.reach(Stage::Lock);
        let AccountLock::Held(held) = self.accounts.lock(auth, id).await? else {
            return Ok(Outcome::Unknown);
        };
        let account = held.account().clone();
        if let Target::Login(identifier) = &request.target
            && !still_named(identifier, &account)
        {
            return Ok(Outcome::Unknown);
        }
        // An account whose registration window passed awaits its removal: no more mail of any
        // flow.
        if !eligible(flow, &account) || AccountStore::window_passed(&held) {
            return Ok(Outcome::NotEligible);
        }
        let hooks = &self.hooks;
        progress.reach(Stage::Profile);
        let Some(profile) = hooks
            .lock_profile_in(held.auth().transaction(), &account)
            .await
            .map_err(FlowError::Hook)?
        else {
            return Ok(Outcome::NoProfile);
        };
        progress.reach(Stage::Admission);
        if !hooks
            .admits_in(held.auth().transaction(), &account, &profile, flow)
            .await
            .map_err(FlowError::Hook)?
        {
            return Ok(Outcome::NotAdmitted);
        }
        let mailed = match policy.mail(flow) {
            Some(mail) => {
                self.mail_link_in(held, flow, mail, &request.context, progress)
                    .await?
            }
            None => {
                self.notice_in(held, policy, &request.context, progress)
                    .await?
            }
        };
        Ok(
            mailed.map_or(Outcome::AllowanceUsedUp, |repeat| Outcome::Mailed {
                repeat,
            }),
        )
    }

    /// The taken-address notice: the owner's address allowance
    /// ([`ADDRESS_TAKEN_NOTICE`](super::ADDRESS_TAKEN_NOTICE), its
    /// own, never the account's activation mail), then the mail and its audit. `None` when the
    /// allowance is used up; `Some(false)` (never a repeat) when it is mailed.
    async fn notice_in(
        &self,
        held: Held<'_>,
        policy: &FlowPolicy,
        context: &H::Context,
        progress: &Progress,
    ) -> Result<Option<bool>, FlowError<H::Error>> {
        let account = held.account().clone();
        let address =
            NormalizedEmail::parse(account.email()).map_err(|_| AccountStoreError::CorruptRow {
                account: account.id(),
                column: "email",
            })?;
        let cooling = held.advance::<Cooldown>();
        progress.reach(Stage::Allowance);
        let decision = self
            .cooldowns
            .try_take_in(
                cooling.auth(),
                purpose(MailFlow::AddressTaken),
                &[CooldownSubject::Address(&address)],
                policy.address_taken_notices(),
            )
            .await?;
        if let AllowanceDecision::UsedUp { .. } = decision {
            return Ok(None);
        }
        let token = cooling.advance::<Token>();
        let key = fresh_key(MailFlow::AddressTaken.as_str())?;
        let mail = FlowMail::AddressTaken(NoticeMail {
            account: &account,
            key: &key,
        });
        self.queue_mail_and_audit(
            &token,
            &mail,
            AccountEvent::AddressTakenNoticed,
            false,
            context,
            Some(progress),
        )
        .await?;
        Ok(Some(false))
    }
}

impl<H: AccountHooks> Inner<H> {
    /// The lifetime of `flow`'s link for `account`: the policy's, and an activation link ends no
    /// later than the account's registration window, after which the account is removed. An
    /// account without one (imported) keeps the policy's lifetime.
    fn link_lifetime(flow: MailFlow, mail: &MailPolicy, account: &Account) -> Lifetime {
        let lifetime = mail.lifetime();
        let Some(window_ends) = account
            .registration_expires_at()
            .filter(|_| flow == MailFlow::Activation)
        else {
            return lifetime;
        };
        match lifetime.cap() {
            Some(cap) if cap <= window_ends => lifetime,
            _ => lifetime.not_after(window_ends),
        }
    }

    /// Plans the link of `flow`, takes its allowance (a repeat's or a new link's) for the held
    /// account, writes the link, and queues its mail and audit. `None` when the allowance is used
    /// up, with nothing written; else whether the live link was mailed again.
    async fn mail_link_in(
        &self,
        held: Held<'_>,
        flow: MailFlow,
        mail: &MailPolicy,
        context: &H::Context,
        progress: &Progress,
    ) -> Result<Option<bool>, FlowError<H::Error>> {
        let account = held.account().clone();
        let purpose = purpose(flow);
        let subject = VerificationSubject::account_of(held.auth())?;
        let target = VerificationTarget::new(account.email())?;
        let plan = self
            .tokens
            .plan_link_in(held.auth(), purpose, &subject, Some(&target))
            .await?;
        let cooling = held.advance::<Cooldown>();
        progress.reach(Stage::Allowance);
        let decision = self
            .cooldowns
            .try_take_in(
                cooling.auth(),
                purpose,
                &[CooldownSubject::Subject(&subject)],
                mail.allowance(plan.is_repeat()),
            )
            .await?;
        if let AllowanceDecision::UsedUp { .. } = decision {
            return Ok(None);
        }
        let token = cooling.advance::<Token>();
        progress.reach(Stage::Link);
        let link = self
            .tokens
            .mail_link_in(
                token.auth(),
                plan,
                Self::link_lifetime(flow, mail, &account),
            )
            .await?;
        let repeat = link.is_repeat();
        let key = fresh_key(flow.as_str())?;
        let mail = FlowMail::Link(LinkMail {
            flow,
            account: &account,
            to: account.email(),
            link: link.secret(),
            expires_at: link.expires_at(),
            repeat,
            key: &key,
        });
        self.queue_mail_and_audit(&token, &mail, flow.event(), repeat, context, Some(progress))
            .await?;
        Ok(Some(repeat))
    }

    /// The mail's outbox row and its audit row (`event`), composed by the product and written by
    /// Forge in the delivery's transaction, under the delivery's own key.
    pub(super) async fn queue_mail_and_audit<S>(
        &self,
        held: &Held<'_, S>,
        mail: &FlowMail<'_>,
        event: AccountEvent,
        repeat: bool,
        context: &H::Context,
        progress: Option<&Progress>,
    ) -> Result<(), FlowError<H::Error>> {
        if let Some(progress) = progress {
            progress.reach(Stage::Mail);
        }
        self.queue_mail_in(held.auth(), mail, context).await?;
        if let Some(progress) = progress {
            progress.reach(Stage::Audit);
        }
        self.audit_in(
            held.auth(),
            &FlowAudit {
                event,
                account: AuditedAccount::Live(held.account()),
                actor: None,
                repeat,
                key: mail.idempotency_key(),
            },
            context,
        )
        .await
    }

    /// The mail's outbox row, composed by the product and written by Forge in `txn`, under the
    /// mail's own key and to the account's address as read under its lock.
    pub(super) async fn queue_mail_in<S, W>(
        &self,
        txn: &AuthTxn<'_, S, W>,
        mail: &FlowMail<'_>,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let outbox_row = self
            .hooks
            .flow_mail(mail, context)
            .map_err(FlowError::Hook)?;
        // Forge's, whatever the product composed: the mail's own key, its recipient (the
        // account's address as read under its lock, or the address the mail names), and the
        // supersede (#149): a link or an address-taken notice
        // mailed again replaces the unsent one before it; a notice of a change never does (each
        // reports its own change). Exact, as the flow holds the account's lock before it reads
        // anything.
        let outbox_row = MailOutboxCreate {
            idempotency_key: mail.idempotency_key().clone(),
            to_address: mail.recipient().to_owned(),
            supersede: mail.supersede(),
            ..outbox_row
        };
        // The key is this mail's own and new: a row already present is a fault.
        if let MailOutboxCreateOutcome::AlreadyPresent(_) = self
            .outbox
            .create_in(&txn.transaction(), outbox_row)
            .await?
        {
            return Err(FlowError::KeyTaken);
        }
        Ok(())
    }

    /// The audit row of `audit`, composed by the product and written by Forge in `txn`, under the
    /// event's own key. `None` from the product (its audit scope declines the entry) writes
    /// nothing, and the transaction goes on.
    pub(super) async fn audit_in<S, A>(
        &self,
        txn: &AuthTxn<'_, S, A>,
        audit: &FlowAudit<'_>,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let Some(audit_row) = self
            .hooks
            .flow_audit(audit, context)
            .map_err(FlowError::Hook)?
        else {
            return Ok(());
        };
        let audit_row = AuditLogCreate {
            idempotency_key: audit.key.clone(),
            ..audit_row
        };
        if let AuditLogCreateOutcome::AlreadyPresent(_) =
            self.audit.create_in(&txn.transaction(), audit_row).await?
        {
            return Err(FlowError::KeyTaken);
        }
        Ok(())
    }
}
