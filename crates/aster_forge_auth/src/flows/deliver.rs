//! One deferred request, in one transaction: the account under its lock, the product's profile
//! and admission, the allowance, the link, the mail and the audit, all within
//! the policy's [`DeliveryDeadline`](super::DeliveryDeadline).

use crate::accounts::lifecycle::{
    self, AccountEvent, Decision, Delivery, Event, Live, Need, Permission, Reason, State,
};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use aster_forge_audit::AuditLogCreateOutcome;
use aster_forge_db::DbError;
use aster_forge_db::transaction::{Attempt, with_transaction_effects_retrying};
use aster_forge_mail::{MailOutboxCreate, MailOutboxCreateOutcome, MailOutboxWake};
use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
use aster_forge_utils::url::PublicOrigin;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::login::LoginIdentifier;
use rand::RngExt as _;

use super::Inner;
use super::error::FlowError;
use super::hooks::{
    AccountHooks, AuditedAccount, FlowAudit, FlowMail, LinkMail, MailFlow, NoticeMail,
};
use super::policy::{FlowLink, FlowPolicy, purpose};
use super::queue::{Request, Target};
use crate::accounts::{Account, AccountLock, AccountStoreError, CorruptValue, Held};
use crate::stage::{Cooldown, NoAccount, Open, Token};
use crate::verification::{
    AllowanceDecision, CooldownSubject, Mailing, VerificationSubject, VerificationTarget,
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
    /// The product's profile and admission (`admission_in`).
    Profile,
    Allowance,
    Link,
    Mail,
    Audit,
    Commit,
}

impl Stage {
    const ALL: [Self; 9] = [
        Self::Begin,
        Self::Retry,
        Self::Lock,
        Self::Profile,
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
    Mailed(Mailing),
    /// No live account has the identifier (now).
    Unknown,
    /// The account's state does not take this flow (disabled, already active).
    NotEligible,
    /// The product has no profile row for it, or does not admit the flow for it.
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
            Self::Mailed(Mailing::New) => "mailed_new",
            Self::Mailed(Mailing::Again) => "mailed_again",
            Self::Unknown => "unknown",
            Self::NotEligible => "not_eligible",
            Self::NotAdmitted => "not_admitted",
            Self::AllowanceUsedUp => "allowance_used_up",
            Self::Disabled => "disabled",
        }
    }
}

/// What the lifecycle calls a queued mail of `flow` (an email change's link is mailed in its
/// request's own transaction, never queued).
const fn delivery_of(flow: MailFlow) -> Option<Delivery> {
    match flow {
        MailFlow::PasswordReset => Some(Delivery::PasswordReset),
        MailFlow::Activation => Some(Delivery::Activation),
        MailFlow::AddressTaken => Some(Delivery::AddressTaken),
        MailFlow::EmailChange => None,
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
    /// (`lock_profile_in`; none refuses), then `admits_in`. The profile comes back with the
    /// permission, for [`Self::flow_mail`] to compose the flow's mail with.
    pub(super) async fn admission_in(
        &self,
        held: &Held<'_>,
        flow: MailFlow,
    ) -> Result<(Permission, Option<H::Profile>), FlowError<H::Error>> {
        let (txn, account) = (held.auth().transaction(), held.account());
        let Some(profile) = self
            .hooks
            .lock_profile_in(txn, account)
            .await
            .map_err(FlowError::Hook)?
        else {
            return Ok((Permission::Refused, None));
        };
        let admitted = self
            .hooks
            .admits_in(txn, account, &profile, flow)
            .await
            .map_err(FlowError::Hook)?;
        Ok((
            if admitted {
                Permission::Allowed
            } else {
                Permission::Refused
            },
            Some(profile),
        ))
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
        // The locked rule, before the lock: an account past its registration window awaits its
        // removal, which waits for the account's lock, so no request for it holds the removal up.
        // Judged again under the lock below.
        let Some(delivery) = delivery_of(request.flow) else {
            return Ok(Outcome::NotEligible);
        };
        let state = State::Live(
            self.accounts
                .live_unlocked(&found)
                .map_err(FlowError::from)?,
        );
        let event = Event::Deliver {
            delivery,
            admitted: None,
        };
        if !lifecycle::preview(state, &event) {
            return Ok(Outcome::NotEligible);
        }
        let id = found.id();
        let progress = Progress::new();
        // Past it, the runner cancels the statement in flight on the server, so the account's
        // row and the connection are free at once, not when a hook's wait ends.
        let deadline = policy.delivery_deadline();
        let connection = AuthConnection::new(self.db());
        let retry = policy.delivery_retry();
        let delivery = with_transaction_effects_retrying(
            &connection,
            &retry,
            || MailOutboxWake::new(self.mail_wakeup.clone()),
            |Attempt { txn, effects, .. }| {
                Box::pin(async {
                    let outcome = self
                        .attempt(txn, id, request, &policy, &progress, effects)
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
        let delivered = delivery.await;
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
        wake: &mut MailOutboxWake,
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
        let Some(delivery) = delivery_of(flow) else {
            return Ok(Outcome::NotEligible);
        };
        let state = State::Live(Live::of(&account, held.locked_at()));
        let mut event = Event::Deliver {
            delivery,
            admitted: None,
        };
        progress.reach(Stage::Profile);
        let mut profile = None;
        let decision = loop {
            match lifecycle::next(state, &mut event) {
                Decision::Need(Need::Admits(ask)) => {
                    let (admitted, locked) = self.admission_in(&held, flow).await?;
                    profile = locked;
                    ask.answer(admitted);
                }
                decision @ (Decision::Next(_) | Decision::Refused(_) | Decision::Need(_)) => {
                    break decision;
                }
            }
        };
        match decision {
            // The account takes the mail: the delivery's own allowance, link and mail follow.
            Decision::Next(_) => {}
            Decision::Refused(refusal) if refusal.reason == Reason::ProductRefused => {
                return Ok(Outcome::NotAdmitted);
            }
            Decision::Refused(_) => return Ok(Outcome::NotEligible),
            Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
        }
        let mailed = match policy.link(flow, held.account()) {
            Some(flow_link) => {
                self.mail_link_in(
                    held,
                    flow,
                    &flow_link,
                    &request.origin,
                    profile.as_ref(),
                    &request.context,
                    progress,
                    wake,
                )
                .await?
            }
            None => {
                self.notice_in(
                    held,
                    policy,
                    profile.as_ref(),
                    &request.context,
                    progress,
                    wake,
                )
                .await?
            }
        };
        Ok(mailed.map_or(Outcome::AllowanceUsedUp, Outcome::Mailed))
    }

    /// The taken-address notice: the owner's address allowance
    /// ([`ADDRESS_TAKEN_NOTICE`](super::ADDRESS_TAKEN_NOTICE), its
    /// own, never the account's activation mail), then the mail and its audit. `None` when the
    /// allowance is used up; `Some(Mailing::New)` (a notice is never mailed again) when it is
    /// mailed.
    async fn notice_in(
        &self,
        held: Held<'_>,
        policy: &FlowPolicy,
        profile: Option<&H::Profile>,
        context: &H::Context,
        progress: &Progress,
        wake: &mut MailOutboxWake,
    ) -> Result<Option<Mailing>, FlowError<H::Error>> {
        let account = held.account().clone();
        let address = NormalizedEmail::parse(account.email()).map_err(|error| {
            AccountStoreError::CorruptRow {
                account: account.id(),
                column: "email",
                problem: CorruptValue::Address(error),
            }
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
            profile,
            AccountEvent::AddressTakenNoticed,
            context,
            Some(progress),
            wake,
        )
        .await?;
        Ok(Some(Mailing::New))
    }
}

impl<H: AccountHooks> Inner<H> {
    /// Plans the link of `flow`, takes its allowance (a repeat's or a new link's) for the held
    /// account, writes the link, and queues its mail and audit. `None` when the allowance is used
    /// up, with nothing written; else whether the live link was mailed again.
    #[expect(
        clippy::too_many_arguments,
        reason = "one delivery carries the held account, its flow, its link, the origin, the profile it locked, the request's context, the deadline's progress and the transaction's mail wake"
    )]
    async fn mail_link_in(
        &self,
        held: Held<'_>,
        flow: MailFlow,
        flow_link: &FlowLink<'_>,
        origin: &PublicOrigin,
        profile: Option<&H::Profile>,
        context: &H::Context,
        progress: &Progress,
        wake: &mut MailOutboxWake,
    ) -> Result<Option<Mailing>, FlowError<H::Error>> {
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
                flow_link.allowances.allowance(&plan),
            )
            .await?;
        if let AllowanceDecision::UsedUp { .. } = decision {
            return Ok(None);
        }
        let token = cooling.advance::<Token>();
        progress.reach(Stage::Link);
        let link = self
            .tokens
            .mail_link_in(token.auth(), plan, flow_link.lifetime)
            .await?;
        let mailing = link.mailing();
        let key = fresh_key(flow.as_str())?;
        let mail = FlowMail::Link(LinkMail {
            flow,
            account: &account,
            to: account.email(),
            origin,
            link: link.secret(),
            expires_at: link.expires_at(),
            mailing,
            key: &key,
        });
        self.queue_mail_and_audit(
            &token,
            &mail,
            profile,
            flow.event(),
            context,
            Some(progress),
            wake,
        )
        .await?;
        Ok(Some(mailing))
    }

    /// The mail's outbox row and its audit row (`event`), composed by the product and written by
    /// Forge in the delivery's transaction, under the delivery's own key. `profile` is the
    /// product's profile row the delivery locked for its admission, when it did.
    #[expect(
        clippy::too_many_arguments,
        reason = "a delivery's mail and audit carry the held account, the mail, its profile, the event, the request's context, the progress and the transaction's wake"
    )]
    pub(super) async fn queue_mail_and_audit<S>(
        &self,
        held: &Held<'_, S>,
        mail: &FlowMail<'_>,
        profile: Option<&H::Profile>,
        event: AccountEvent,
        context: &H::Context,
        progress: Option<&Progress>,
        wake: &mut MailOutboxWake,
    ) -> Result<(), FlowError<H::Error>> {
        if let Some(progress) = progress {
            progress.reach(Stage::Mail);
        }
        self.queue_mail_in(held.auth(), mail, profile, context, wake)
            .await?;
        if let Some(progress) = progress {
            progress.reach(Stage::Audit);
        }
        self.audit_in(
            held.auth(),
            &FlowAudit {
                event,
                account: AuditedAccount::Live(held.account()),
                actor: None,
                // Only a link mail has a mailing; a notice or a code is no link.
                mailing: if let FlowMail::Link(link) = mail {
                    Some(link.mailing)
                } else {
                    None
                },
                #[cfg(feature = "external")]
                identity: None,
                key: mail.idempotency_key(),
            },
            context,
        )
        .await
    }

    /// The mail's outbox row, composed by the product and written by Forge in `txn`, under the
    /// mail's own key and to the account's address as read under its lock. `profile` is the
    /// product's profile row the delivery locked for its admission, when it did; a mail composed
    /// outside such a delivery gets `None`.
    pub(super) async fn queue_mail_in<S, W: crate::stage::Holder>(
        &self,
        txn: &AuthTxn<'_, S, W>,
        mail: &FlowMail<'_>,
        profile: Option<&H::Profile>,
        context: &H::Context,
        wake: &mut MailOutboxWake,
    ) -> Result<(), FlowError<H::Error>> {
        let draft = self
            .hooks
            .flow_mail(mail, profile, context)
            .map_err(FlowError::Hook)?;
        // Forge's, not the hook's: the mail's own key, its recipient (the account's address as
        // read under its lock, or the address the mail names), and the supersede (#149): a link
        // or an address-taken notice mailed again replaces the unsent one before it; a notice of
        // a change never does (each reports its own change). Exact, as the flow holds the
        // account's lock before it reads anything.
        let outbox_row = MailOutboxCreate {
            idempotency_key: mail.idempotency_key().as_str().to_owned(),
            template_code: draft.template_code,
            to_address: mail.recipient().to_owned(),
            to_name: draft.to_name,
            payload_json: draft.payload_json,
            supersede: mail.supersede(),
        };
        // The key is this mail's own and new: a row already present is a fault.
        if let MailOutboxCreateOutcome::AlreadyPresent(_) = self
            .outbox
            .create_in(&txn.transaction(), outbox_row, wake)
            .await?
        {
            return Err(FlowError::KeyTaken);
        }
        Ok(())
    }

    /// The audit row of `audit`, composed by the product and written by Forge in `txn`, under the
    /// event's own key. `None` from the product (its audit scope declines the entry) writes
    /// nothing, and the transaction goes on.
    pub(super) async fn audit_in<S, A: crate::stage::Holder>(
        &self,
        txn: &AuthTxn<'_, S, A>,
        audit: &FlowAudit<'_>,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let Some(draft) = self
            .hooks
            .flow_audit(audit, context)
            .map_err(FlowError::Hook)?
        else {
            return Ok(());
        };
        let audit_row = draft.with_key(audit.idempotency_key().clone());
        if let AuditLogCreateOutcome::AlreadyPresent(_) =
            self.audit.create_in(&txn.transaction(), audit_row).await?
        {
            return Err(FlowError::KeyTaken);
        }
        Ok(())
    }
}
