//! Changing an account's address by its owner (design §3.4): asked for in a signed-in session,
//! confirmed by a link mailed to the new address and opened in a session of the same account.
//! [`AccountFlows::request_email_change`], [`AccountFlows::resend_email_change`],
//! [`AccountFlows::cancel_email_change`], [`AccountFlows::confirm_email_change`].

use crate::accounts::lifecycle::{
    self, AccountEvent, AddressCheck, Decision, Effects, Event, Live, MailedLink, Need, Permission,
    Reason, State, Transition, Write,
};
use std::time::Duration;

use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
use aster_forge_utils::url::{PublicOrigin, RequestOrigin};
use aster_forge_validation::email::NormalizedEmail;

use super::deliver::fresh_key;
use super::error::FlowError;
use super::execute::Executed;
use super::hooks::{
    AccountHooks, AddressNotice, AuditedAccount, FlowAudit, FlowMail, LinkMail, MailFlow,
};
use super::policy::{FlowPolicy, purpose};
use super::{AccountFlows, Inner};
use crate::accounts::{Account, AddressWrite};
use crate::sessions::{HeldSession, Recency, SessionLock, SessionProof};
use crate::stage::{Cooldown, NoAccount, Open, Token};
use crate::verification::{
    AllowanceDecision, CooldownSubject, FoundLink, LinkSecret, VerificationSubject,
    VerificationTarget,
};
use crate::{AuthConnection, AuthTxn};

/// What [`AccountFlows::request_email_change`] and [`AccountFlows::resend_email_change`]
/// answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum EmailChangeRequest {
    /// "Confirmation sent to the new address": the same whether the address is free or another
    /// account's, and whether its own allowance let a mail go.
    Sent,
    /// The address is the account's own, already proven: nothing written.
    SameAddress,
    /// Not an address. Nothing written.
    InvalidAddress,
    /// The product's address policy refuses it. Audited, nothing else written.
    Refused,
    /// The account's own allowance is used up. Nothing written.
    Limited {
        /// How long until it may ask again.
        retry_after: Duration,
    },
    /// Nothing is pending (a resend): nothing written.
    NothingPending,
    /// The session ended, or (for a new address) the sign-in is not recent: confirm who you are
    /// (`AccountStore::reverify`) or sign in again. Nothing written.
    SignInAgain,
}

/// What [`AccountFlows::cancel_email_change`] answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum EmailChangeCancel {
    /// The pending change and its link are gone.
    Cancelled,
    /// Nothing was pending.
    NothingPending,
    /// The session ended. Nothing written.
    SignInAgain,
}

/// What [`AccountFlows::confirm_email_change`] answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum EmailChangeConfirmation {
    /// The account has the new address, proven; the former one got a notice.
    Changed,
    /// The new address was taken meanwhile: "choose another address". The link is spent and
    /// nothing is pending any more.
    ChooseAnother,
    /// "Link not valid": unknown, used, expired or superseded, another account's, or the account
    /// has another address or change pending now, or the product refuses the address now. One
    /// answer for all.
    LinkNotValid,
    /// The session ended: sign in, then open the link again. Nothing written.
    SignInAgain,
}

/// What a request's allowances are judged by.
struct Opens<'a> {
    /// The address is the account's own: no allowance of its own.
    own: bool,
    allowance: &'a crate::verification::Allowance,
}

/// Why a confirmation's transaction rolls back.
enum Abort<E> {
    Failed(FlowError<E>),
    /// The new address's unique index refused the write: another account took it meanwhile.
    Taken,
    /// The link was spent or replaced meanwhile.
    LinkGone,
}

impl<E> From<FlowError<E>> for Abort<E> {
    fn from(error: FlowError<E>) -> Self {
        Self::Failed(error)
    }
}

impl<E> From<crate::accounts::AccountStoreError> for Abort<E> {
    fn from(error: crate::accounts::AccountStoreError) -> Self {
        Self::Failed(error.into())
    }
}

impl<E> From<crate::verification::VerificationStoreError> for Abort<E> {
    fn from(error: crate::verification::VerificationStoreError) -> Self {
        Self::Failed(error.into())
    }
}

impl<E> From<crate::verification::CooldownStoreError> for Abort<E> {
    fn from(error: crate::verification::CooldownStoreError) -> Self {
        Self::Failed(error.into())
    }
}

impl<E> From<aster_forge_db::DbError> for Abort<E> {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Failed(FlowError::Database(error))
    }
}

impl<E> From<aster_forge_utils::idempotency_key::IdempotencyKeyError> for Abort<E> {
    fn from(error: aster_forge_utils::idempotency_key::IdempotencyKeyError) -> Self {
        Self::Failed(error.into())
    }
}

impl<E> std::fmt::Display for Abort<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Failed(_) => "the email change failed",
            Self::Taken => "the new address was taken meanwhile",
            Self::LinkGone => "the email change's link is gone",
        })
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Asks to change the address of the account `proof`'s session to `new` (design §3.4), in a
    /// transaction of its own under the account's lock. A new address needs a recent sign-in.
    /// Then, under the product's address policy ([`AccountHooks::admits_new_address_in`]): the
    /// account's allowance, the pending address, a link (target: the new address), and the new
    /// address's allowance. A free address gets the link ([`FlowMail::Link`] with
    /// [`MailFlow::EmailChange`]); another account's gets a notice ([`FlowMail::AddressInUse`])
    /// and never the secret; an address whose allowance is used up gets nothing. One answer,
    /// [`EmailChangeRequest::Sent`], for all three, and the same writes. The account's own
    /// address, unproven, gets a link to itself. Audited
    /// ([`AccountEvent::EmailChangeRequested`]). Nothing pending holds the address: another
    /// account may still take it until the change is confirmed.
    ///
    /// The account lifecycle decides it ([`Event::RequestEmailChange`]): the refusals, and the
    /// pending address as the decision's one write. That write is the one the flow applies itself,
    /// not the executor, through the executor's own write path: the account's allowance is a
    /// cooldown-stage write that must come before it, so a used-up allowance writes nothing.
    ///
    /// # Errors
    ///
    /// [`FlowError::NoPublicOrigin`] while no public origin is configured (the link points at
    /// the one `request` names, else the first). A store's or a hook's error, and
    /// `DbError::PastDeadline` past the policy's delivery deadline. Nothing was written, unless
    /// the error says the commit's outcome is unknown.
    pub async fn request_email_change(
        &self,
        proof: &SessionProof,
        new: &str,
        request: &RequestOrigin,
        context: &H::Context,
    ) -> Result<EmailChangeRequest, FlowError<H::Error>> {
        let Ok(address) = NormalizedEmail::parse(new) else {
            return Ok(EmailChangeRequest::InvalidAddress);
        };
        let inner = &self.inner;
        // Whether it is a new address (a recent sign-in) is read before the lock, and again
        // under it.
        let Some(account) = inner.accounts.find_in(inner.db(), proof.account()).await? else {
            return Ok(EmailChangeRequest::SignInAgain);
        };
        let own = account.email() == address.as_str();
        let policy = inner.policy();
        let origin = policy.link_origin(request)?;
        let answer = with_transaction_retrying(
            &AuthConnection::new(inner.db()),
            &policy.delivery_retry(),
            |Attempt { txn, .. }| {
                Box::pin(inner.request_in(
                    txn,
                    proof,
                    Some((&address, own)),
                    &policy,
                    &origin,
                    context,
                ))
            },
            |error: &FlowError<H::Error>| error.is_retryable(|hook| inner.hooks.is_retryable(hook)),
        )
        .await;
        inner.wake_if_sent(&answer);
        answer
    }

    /// Mails the pending email change's link again (or its notice), as
    /// [`Self::request_email_change`] does for the pending address read under the lock, at any
    /// sign-in age: the same link while half its lifetime is left.
    /// [`EmailChangeRequest::NothingPending`] when nothing is.
    ///
    /// # Errors
    ///
    /// As [`Self::request_email_change`].
    pub async fn resend_email_change(
        &self,
        proof: &SessionProof,
        request: &RequestOrigin,
        context: &H::Context,
    ) -> Result<EmailChangeRequest, FlowError<H::Error>> {
        let inner = &self.inner;
        let policy = inner.policy();
        let origin = policy.link_origin(request)?;
        let answer = with_transaction_retrying(
            &AuthConnection::new(inner.db()),
            &policy.delivery_retry(),
            |Attempt { txn, .. }| {
                Box::pin(inner.request_in(txn, proof, None, &policy, &origin, context))
            },
            |error: &FlowError<H::Error>| error.is_retryable(|hook| inner.hooks.is_retryable(hook)),
        )
        .await;
        inner.wake_if_sent(&answer);
        answer
    }

    /// Cancels the pending email change: the pending address and its link go. Audited
    /// ([`AccountEvent::EmailChangeCancelled`]).
    ///
    /// # Errors
    ///
    /// As [`Self::request_email_change`].
    pub async fn cancel_email_change(
        &self,
        proof: &SessionProof,
        context: &H::Context,
    ) -> Result<EmailChangeCancel, FlowError<H::Error>> {
        let inner = &self.inner;
        let retry = inner.policy().delivery_retry();
        with_transaction_retrying(
            &AuthConnection::new(inner.db()),
            &retry,
            |Attempt { txn, .. }| Box::pin(inner.cancel_in(txn, proof, context)),
            |error: &FlowError<H::Error>| error.is_retryable(|hook| inner.hooks.is_retryable(hook)),
        )
        .await
    }

    /// Confirms an email change with its link `secret`, in a session of the account it is for
    /// (D1: opened anywhere else it changes nothing). Under the account's lock the link must be
    /// for the account's pending address, the product must still admit it, and no other account
    /// may have it (a locking read). Then the address is the account's, proven now, nothing is
    /// pending, the change's allowance is cleared, the link is spent, the former address gets a
    /// notice ([`FlowMail::EmailChanged`]) and the change is audited
    /// ([`AccountEvent::EmailChanged`]). The session version does not move: the password is
    /// unchanged. A reset link to the former address dies with it, as its address no longer
    /// matches. An address taken meanwhile spends the link and clears the pending change
    /// ([`EmailChangeConfirmation::ChooseAnother`]); one the unique index refuses, as another
    /// transaction took it after the locking read, is confirmed again in a fresh transaction,
    /// which finds it taken and does the same. Should every retry within the delivery deadline
    /// meet a refused write, the answer is still `ChooseAnother` with nothing written: the link
    /// stays live and the change pending until the link is opened again, which then finds the
    /// address taken and spends it.
    ///
    /// # Errors
    ///
    /// As [`Self::request_email_change`].
    pub async fn confirm_email_change(
        &self,
        secret: &str,
        proof: &SessionProof,
        context: &H::Context,
    ) -> Result<EmailChangeConfirmation, FlowError<H::Error>> {
        let inner = &self.inner;
        let Some(secret) = LinkSecret::parse(secret) else {
            return Ok(EmailChangeConfirmation::LinkNotValid);
        };
        let Some(found) = inner
            .tokens
            .find_link(purpose(MailFlow::EmailChange), &secret)
            .await?
        else {
            return Ok(EmailChangeConfirmation::LinkNotValid);
        };
        if found.subject().account() != Some(proof.account()) {
            return Ok(EmailChangeConfirmation::LinkNotValid);
        }
        let retry = inner.policy().delivery_retry();
        let confirmed = with_transaction_retrying(
            &AuthConnection::new(inner.db()),
            &retry,
            |Attempt { txn, .. }| Box::pin(inner.confirm_in(txn, proof, &found, context)),
            // A write the unique index refused is tried again: the retry's locking read sees the
            // committed row and spends the link and clears the pending change, so every backend
            // ends alike (on `MySQL` the first locking read already waits for that row).
            |abort: &Abort<H::Error>| match abort {
                Abort::Failed(error) => error.is_retryable(|hook| inner.hooks.is_retryable(hook)),
                Abort::Taken => true,
                Abort::LinkGone => false,
            },
        )
        .await;
        // The notice committed, or may have: wake the outbox consumer.
        if matches!(&confirmed, Ok(EmailChangeConfirmation::Changed))
            || matches!(&confirmed, Err(Abort::Failed(FlowError::Database(error))) if error.kind() == aster_forge_db::DbErrorKind::OutcomeUnknown)
        {
            inner.mail_wakeup.notify();
        }
        let answer = match confirmed {
            Ok(answer) => answer,
            Err(Abort::Taken) => EmailChangeConfirmation::ChooseAnother,
            Err(Abort::LinkGone) => EmailChangeConfirmation::LinkNotValid,
            Err(Abort::Failed(error)) => return Err(error),
        };
        Ok(answer)
    }
}

impl<H: AccountHooks> Inner<H> {
    /// After the transaction, the outbox consumer is woken for a mail the request queued, or may
    /// have (a commit whose outcome is unknown), as every flow does.
    fn wake_if_sent(&self, answer: &Result<EmailChangeRequest, FlowError<H::Error>>) {
        if matches!(answer, Ok(EmailChangeRequest::Sent))
            || matches!(answer, Err(FlowError::Database(error)) if error.kind() == aster_forge_db::DbErrorKind::OutcomeUnknown)
        {
            self.mail_wakeup.notify();
        }
    }

    /// A request's (`Some`: the address, and whether it is the account's own) or a resend's
    /// (`None`: the pending one) transaction.
    async fn request_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        proof: &SessionProof,
        asked: Option<(&NormalizedEmail, bool)>,
        policy: &FlowPolicy,
        origin: &PublicOrigin,
        context: &H::Context,
    ) -> Result<EmailChangeRequest, FlowError<H::Error>> {
        let recency = match asked {
            Some((_, false)) => Recency::Recent,
            Some((_, true)) | None => Recency::Any,
        };
        let SessionLock::Held(held) = self.accounts.lock_session(auth, proof, recency).await?
        else {
            return Ok(EmailChangeRequest::SignInAgain);
        };
        let current = held.held().account().email().to_owned();
        let address = match asked {
            // A new address read before the lock is now the account's own: ask again.
            Some((address, false)) if address.as_str() == current => {
                return Ok(EmailChangeRequest::SignInAgain);
            }
            Some((address, true)) if address.as_str() != current => {
                return Ok(EmailChangeRequest::SignInAgain);
            }
            Some((address, _)) => address.clone(),
            None => match self.accounts.pending_email_in(held.held()).await? {
                Some(address) => address,
                None => return Ok(EmailChangeRequest::NothingPending),
            },
        };
        self.send_in(held, &address, policy, origin, context).await
    }

    /// The request's writes and mail, for `address`, under the session's lock.
    async fn send_in(
        &self,
        held: HeldSession<'_>,
        address: &NormalizedEmail,
        policy: &FlowPolicy,
        origin: &PublicOrigin,
        context: &H::Context,
    ) -> Result<EmailChangeRequest, FlowError<H::Error>> {
        let lock = held.held();
        let own = lock.account().email() == address.as_str();
        let state = State::Live(Live::of(lock.account(), lock.locked_at()));
        let mut event = Event::RequestEmailChange {
            address,
            own,
            admitted: None,
        };
        let decision = loop {
            match lifecycle::next(state, &mut event) {
                Decision::Need(Need::AdmitsNewAddress { address, ask }) => ask.answer(
                    if self
                        .hooks
                        .admits_new_address_in(lock.auth().transaction(), lock.account(), address)
                        .await
                        .map_err(FlowError::Hook)?
                    {
                        Permission::Allowed
                    } else {
                        Permission::Refused
                    },
                ),
                decision => break decision,
            }
        };
        let pending = match decision {
            Decision::Next(transition) => pending_write(transition)?,
            Decision::Refused(refusal) if refusal.reason == Reason::NothingToDo => {
                return Ok(EmailChangeRequest::SameAddress);
            }
            Decision::Refused(refusal) => {
                let held = held.into_held();
                let refused = Transition {
                    state,
                    effects: Effects {
                        audits: refusal.audits,
                        ..Effects::default()
                    },
                };
                return match self.execute_in(held, None, refused, Some(context)).await? {
                    Executed::Kept { .. } => Ok(EmailChangeRequest::Refused),
                    Executed::Deleted(_)
                    | Executed::Removed
                    | Executed::Gone
                    | Executed::LinkGone => Err(FlowError::LifecycleMismatch),
                };
            }
            Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
        };
        let mail = policy.email_change();
        let flow_purpose = purpose(MailFlow::EmailChange);
        let subject = VerificationSubject::account_of(held.held().auth())?;
        let target = VerificationTarget::new(address.as_str())?;
        let plan = self
            .tokens
            .plan_link_in(held.held().auth(), flow_purpose, &subject, Some(&target))
            .await?;
        // Read before any write, without a lock (the confirmation checks again with one), so a
        // request never waits on the owner's row: whether another account has the address only
        // chooses the mail's content, never the answer, the writes or the time taken.
        let taken = !own
            && self
                .accounts
                .address_in_use_in(held.held(), address)
                .await?;
        let cooling = held.into_held().advance::<Cooldown>();
        let opens = Opens {
            own,
            allowance: mail.allowance(&plan),
        };
        let address_open = match self
            .take_allowances_in(cooling.auth(), &subject, address, &opens)
            .await?
        {
            Ok(open) => open,
            Err(retry_after) => return Ok(EmailChangeRequest::Limited { retry_after }),
        };
        let mut linking = cooling.advance::<Token>();
        // The one exception to "the executor applies what `next` decided": the pending address is
        // written here, after the account's allowance (a cooldown-stage write) was taken, so a
        // used-up allowance writes nothing; through the executor's own write path.
        if self.accounts.write_in(&mut linking, &pending).await? != AddressWrite::Done {
            return Err(FlowError::LifecycleMismatch);
        }
        let account = linking.account().clone();
        let link = self
            .tokens
            .mail_link_in(linking.auth(), plan, mail.lifetime())
            .await?;
        let key = fresh_key(MailFlow::EmailChange.as_str())?;
        // One allowance slot of the address, whichever mail it gets: a free address the link,
        // another account's the notice.
        if address_open && taken {
            let notice = FlowMail::AddressInUse(AddressNotice {
                account: &account,
                to: address.as_str(),
                key: &key,
            });
            self.queue_mail_in(linking.auth(), &notice, context).await?;
        } else if address_open {
            let mail = FlowMail::Link(LinkMail {
                flow: MailFlow::EmailChange,
                account: &account,
                to: address.as_str(),
                origin,
                link: link.secret(),
                expires_at: link.expires_at(),
                mailing: link.mailing(),
                key: &key,
            });
            self.queue_mail_in(linking.auth(), &mail, context).await?;
        }
        self.audit_in(
            linking.auth(),
            &FlowAudit {
                event: AccountEvent::EmailChangeRequested,
                account: AuditedAccount::Live(&account),
                actor: None,
                mailing: Some(link.mailing()),
                key: &key,
            },
            context,
        )
        .await?;
        Ok(EmailChangeRequest::Sent)
    }

    /// The request's allowances, in the `Cooldown` stage: the account's (`Err` with its wait when
    /// used up), then the address's, one slot kind whether the address is free or another
    /// account's. Whether the address may get a mail.
    async fn take_allowances_in(
        &self,
        cooling: &AuthTxn<'_, Cooldown>,
        subject: &VerificationSubject,
        address: &NormalizedEmail,
        opens: &Opens<'_>,
    ) -> Result<Result<bool, Duration>, FlowError<H::Error>> {
        let flow_purpose = purpose(MailFlow::EmailChange);
        if let AllowanceDecision::UsedUp { retry_after } = self
            .cooldowns
            .try_take_in(
                cooling,
                flow_purpose,
                &[CooldownSubject::Subject(subject)],
                opens.allowance,
            )
            .await?
        {
            return Ok(Err(retry_after));
        }
        // The new address's own allowance; the account's own address has none apart.
        let address_open = opens.own
            || matches!(
                self.cooldowns
                    .try_take_in(
                        cooling,
                        flow_purpose,
                        &[CooldownSubject::Address(address)],
                        opens.allowance,
                    )
                    .await?,
                AllowanceDecision::Taken
            );
        Ok(Ok(address_open))
    }

    /// The cancellation's transaction: [`Event::CancelEmailChange`] decided under the session's
    /// lock and executed.
    async fn cancel_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        proof: &SessionProof,
        context: &H::Context,
    ) -> Result<EmailChangeCancel, FlowError<H::Error>> {
        let SessionLock::Held(held) = self
            .accounts
            .lock_session(auth, proof, Recency::Any)
            .await?
        else {
            return Ok(EmailChangeCancel::SignInAgain);
        };
        let held = held.into_held();
        let state = State::Live(Live::of(held.account(), held.locked_at()));
        let transition = match lifecycle::next(state, &mut Event::CancelEmailChange) {
            Decision::Next(transition) => transition,
            Decision::Refused(refusal) if refusal.reason == Reason::NothingToDo => {
                return Ok(EmailChangeCancel::NothingPending);
            }
            Decision::Refused(_) | Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
        };
        match self
            .execute_in(held, None, transition, Some(context))
            .await?
        {
            Executed::Kept { .. } => Ok(EmailChangeCancel::Cancelled),
            Executed::Deleted(_) | Executed::Removed | Executed::Gone | Executed::LinkGone => {
                Err(FlowError::LifecycleMismatch)
            }
        }
    }

    /// The confirmation's transaction: [`Event::ConfirmEmailChange`] decided under the session's
    /// lock (the product's admission of the pending address, then whether another live account
    /// has it, asked when it needs them) and executed. A refusal writes only its audit.
    async fn confirm_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        proof: &SessionProof,
        found: &FoundLink,
        context: &H::Context,
    ) -> Result<EmailChangeConfirmation, Abort<H::Error>> {
        let SessionLock::Held(held) = self
            .accounts
            .lock_session(auth, proof, Recency::Any)
            .await?
        else {
            return Ok(EmailChangeConfirmation::SignInAgain);
        };
        let held = held.into_held();
        let target = found.target().map(VerificationTarget::value);
        let pending = self.accounts.pending_email_in(&held).await?;
        let address = pending.filter(|pending| target == Some(pending.as_str()));
        let state = State::Live(Live::of(held.account(), held.locked_at()));
        let mut event = Event::ConfirmEmailChange {
            link: MailedLink(found),
            address: address.as_ref(),
            admitted: None,
            check: None,
        };
        let mut taken = false;
        let decision = loop {
            match lifecycle::next(state, &mut event) {
                Decision::Need(Need::AdmitsNewAddress { address, ask }) => ask.answer(
                    if self
                        .hooks
                        .admits_new_address_in(held.auth().transaction(), held.account(), address)
                        .await
                        .map_err(FlowError::Hook)?
                    {
                        Permission::Allowed
                    } else {
                        Permission::Refused
                    },
                ),
                Decision::Need(Need::CheckAddress { address, ask }) => {
                    taken = self.accounts.address_taken_in(&held, address).await?;
                    ask.answer(if taken {
                        AddressCheck::Taken
                    } else {
                        AddressCheck::Free
                    });
                }
                decision => break decision,
            }
        };
        let (transition, answer) = match decision {
            Decision::Next(transition) if taken => {
                (transition, EmailChangeConfirmation::ChooseAnother)
            }
            Decision::Next(transition) => (transition, EmailChangeConfirmation::Changed),
            Decision::Refused(refusal) => (
                Transition {
                    state,
                    effects: Effects {
                        audits: refusal.audits,
                        ..Effects::default()
                    },
                },
                EmailChangeConfirmation::LinkNotValid,
            ),
            Decision::Need(_) => return Err(FlowError::LifecycleMismatch.into()),
        };
        match self.execute_in(held, None, transition, Some(context)).await {
            Ok(Executed::Kept { .. }) => Ok(answer),
            Ok(Executed::LinkGone) => Err(Abort::LinkGone),
            Err(FlowError::AddressTakenMeanwhile) => Err(Abort::Taken),
            Ok(Executed::Deleted(_) | Executed::Removed | Executed::Gone) => {
                Err(FlowError::LifecycleMismatch.into())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Audits `event` of `account`, caused by its owner, under its own key.
    pub(super) async fn audit_owner_in<S>(
        &self,
        auth: &AuthTxn<'_, S>,
        event: AccountEvent,
        account: &Account,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let key = fresh_key(event.as_str())?;
        self.audit_in(
            auth,
            &FlowAudit {
                event,
                account: AuditedAccount::Live(account),
                actor: None,
                mailing: None,
                key: &key,
            },
            context,
        )
        .await
    }
}

/// The one write an email-change request's decision may carry, the pending address
/// ([`Event::RequestEmailChange`]): any other shape is the lifecycle's and the flow's rules apart.
fn pending_write<E>(transition: Transition<'_>) -> Result<Write<'_>, FlowError<E>> {
    let Transition { mut effects, .. } = transition;
    let writes = std::mem::take(&mut effects.writes);
    match writes.as_slice() {
        &[write @ Write::PendingEmail(Some(_))] if effects == Effects::default() => Ok(write),
        _ => Err(FlowError::LifecycleMismatch),
    }
}
