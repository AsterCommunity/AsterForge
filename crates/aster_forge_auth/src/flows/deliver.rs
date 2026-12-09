//! One deferred request, in one transaction: the account under its lock, the product's profile
//! and admission, the allowance, the link, the mail and the audit, all within
//! [`DELIVERY_DEADLINE`].

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use aster_forge_audit::{AuditLogCreate, AuditLogCreateOutcome};
use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, with_transaction_retry};
use aster_forge_mail::{MailOutboxCreate, MailOutboxCreateOutcome};
use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
use aster_forge_validation::identity::login::LoginIdentifier;
use rand::RngExt as _;

use super::Inner;
use super::error::FlowError;
use super::hooks::{AccountHooks, LinkAudit, LinkMail, MailFlow};
use super::policy::{MailPolicy, purpose};
use super::queue::Request;
use crate::accounts::{Account, AccountLock, AccountStatus, EmailStanding};
use crate::stage::{Cooldown, NoAccount, Open, Token};
use crate::verification::{
    AllowanceDecision, CooldownSubject, IssuedLink, VerificationSubject, VerificationTarget,
};
use crate::{AccountId, AuthConnection, AuthTxn};

/// How long one delivery may take: its transaction from the account's lock to the commit, the
/// product's hooks and any deadlock retry included. A delivery past it is rolled back (the account,
/// its allowance slots and its link row are free again at once) and dropped, with one WARN naming
/// the flow and the stage it was in; it is not retried. Past it at the `commit` stage, the commit
/// may have landed: the WARN says so by its stage. Forge writes the outbox and audit rows itself,
/// so a delivery takes milliseconds; the deadline bounds what a profile or admission hook that
/// waits on the network would otherwise hold: the account's row, against its sign-in and its
/// password change, one of the worker's two delivery slots, and a database connection.
pub const DELIVERY_DEADLINE: Duration = Duration::from_secs(10);

/// The idempotency key of one delivery's outbox and audit rows: the flow and 128 random bits, so a
/// link mailed again is a mail and an entry of its own. A deadlock retry draws a new one: the
/// rolled-back attempt left no row. A commit whose outcome is lost is not retried. This departs on
/// purpose from `MailOutboxCreate::idempotency_key`'s advice (a key derived from the action):
/// a derived key would collide on a link mailed again. The prefix, a flow name and 32 hex digits
/// always make a valid key; an error would end the delivery.
fn delivery_key(flow: MailFlow) -> Result<IdempotencyKey, IdempotencyKeyError> {
    let mut bytes = [0_u8; 16];
    rand::rng().fill(&mut bytes[..]);
    IdempotencyKey::parse(&format!(
        "aster-forge-auth:{}:{}",
        flow.as_str(),
        data_encoding::HEXLOWER.encode(&bytes)
    ))
}

/// Where a delivery is, for the WARN of one past [`DELIVERY_DEADLINE`].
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
struct Progress(AtomicU8);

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
    /// Past [`DELIVERY_DEADLINE`], at this stage: rolled back.
    PastDeadline(Stage),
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
    /// The account's state does not take this flow (disabled, awaiting a claim, already active).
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
/// unproven or proven; an activation mail for one awaiting activation. Never for a disabled one
/// or one awaiting a claim.
fn eligible(flow: MailFlow, account: &Account) -> bool {
    if account.status() != AccountStatus::Active {
        return false;
    }
    match flow {
        MailFlow::PasswordReset => !matches!(account.standing(), EmailStanding::AwaitingClaim),
        MailFlow::Activation => matches!(account.standing(), EmailStanding::AwaitingActivation),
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
            Err(Dropped::PastDeadline(stage)) => aster_forge_logging::warn!(
                flow = flow.as_str(),
                stage = stage.as_str(),
                deadline_ms = u64::try_from(DELIVERY_DEADLINE.as_millis()).unwrap_or(u64::MAX),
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
        let Some(found) = self
            .accounts
            .find_login_in(self.db(), &request.identifier)
            .await
            .map_err(FlowError::from)?
        else {
            return Ok(Outcome::Unknown);
        };
        let id = found.account().id();
        let progress = Progress::new();
        // Dropping the transaction's future at the deadline rolls it back.
        let connection = AuthConnection::new(self.db());
        let retry = RetryConfig::deadlock();
        let delivery = with_transaction_retry(
            &connection,
            &retry,
            |Attempt { txn, .. }| {
                Box::pin(async {
                    let outcome = self
                        .attempt(txn, id, request, policy.mail(request.flow), &progress)
                        .await;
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
        match tokio::time::timeout(DELIVERY_DEADLINE, delivery).await {
            Ok(outcome) => Ok(outcome?),
            Err(_) => Err(Dropped::PastDeadline(progress.stage())),
        }
    }

    async fn attempt(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        id: AccountId,
        request: &Request<H::Context>,
        mail: &MailPolicy,
        progress: &Progress,
    ) -> Result<Outcome, FlowError<H::Error>> {
        let flow = request.flow;
        progress.reach(Stage::Lock);
        let AccountLock::Held(held) = self.accounts.lock(auth, id).await? else {
            return Ok(Outcome::Unknown);
        };
        let account = held.account().clone();
        if !still_named(&request.identifier, &account) {
            return Ok(Outcome::Unknown);
        }
        if !eligible(flow, &account) {
            return Ok(Outcome::NotEligible);
        }
        let hooks = &self.hooks;
        progress.reach(Stage::Profile);
        let Some(profile) = hooks
            .lock_profile_in(held.auth(), &account)
            .await
            .map_err(FlowError::Hook)?
        else {
            return Ok(Outcome::NoProfile);
        };
        progress.reach(Stage::Admission);
        if !hooks
            .admits_in(held.auth(), &account, &profile, flow)
            .await
            .map_err(FlowError::Hook)?
        {
            return Ok(Outcome::NotAdmitted);
        }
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
            return Ok(Outcome::AllowanceUsedUp);
        }
        let token = cooling.advance::<Token>();
        progress.reach(Stage::Link);
        let link = self
            .tokens
            .mail_link_in(token.auth(), plan, mail.lifetime())
            .await?;
        let repeat = link.is_repeat();
        self.queue_mail_and_audit(token.auth(), &account, &link, request, progress)
            .await?;
        Ok(Outcome::Mailed { repeat })
    }

    /// The link's outbox row and audit row, composed by the product and written by Forge in the
    /// delivery's transaction, under the delivery's own key.
    async fn queue_mail_and_audit(
        &self,
        txn: &AuthTxn<'_, Token>,
        account: &Account,
        link: &IssuedLink,
        request: &Request<H::Context>,
        progress: &Progress,
    ) -> Result<(), FlowError<H::Error>> {
        let (flow, hooks, repeat) = (request.flow, &self.hooks, link.is_repeat());
        let key = delivery_key(flow)?;
        progress.reach(Stage::Mail);
        let outbox_row = hooks
            .link_mail(
                &LinkMail {
                    flow,
                    account,
                    link: link.secret(),
                    expires_at: link.expires_at(),
                    repeat,
                    key: &key,
                },
                &request.context,
            )
            .map_err(FlowError::Hook)?;
        // Forge's, whatever the product composed: the delivery's own key, and the account's
        // address as read under its lock.
        let outbox_row = MailOutboxCreate {
            idempotency_key: key.clone(),
            to_address: account.email().to_owned(),
            ..outbox_row
        };
        let db = txn.transaction();
        // The key is this delivery's own and new: a row already present is a fault.
        if let MailOutboxCreateOutcome::AlreadyPresent(_) =
            self.outbox.create_in(&db, outbox_row).await?
        {
            return Err(FlowError::KeyTaken);
        }
        progress.reach(Stage::Audit);
        let audit_row = hooks
            .link_audit(
                &LinkAudit {
                    flow,
                    account,
                    repeat,
                    key: &key,
                },
                &request.context,
            )
            .map_err(FlowError::Hook)?;
        // `None`: the product's audit scope declined the entry; the link is mailed all the same.
        if let Some(audit_row) = audit_row {
            let audit_row = AuditLogCreate {
                idempotency_key: key,
                ..audit_row
            };
            if let AuditLogCreateOutcome::AlreadyPresent(_) =
                self.audit.create_in(&db, audit_row).await?
            {
                return Err(FlowError::KeyTaken);
            }
        }
        Ok(())
    }
}
