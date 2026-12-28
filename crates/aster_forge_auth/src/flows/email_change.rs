//! Changing an account's address by its owner (design §3.4): asked for in a signed-in session,
//! confirmed by a link mailed to the new address and opened in a session of the same account.
//! [`AccountFlows::request_email_change`], [`AccountFlows::resend_email_change`],
//! [`AccountFlows::cancel_email_change`], [`AccountFlows::confirm_email_change`].

use crate::accounts::lifecycle::{
    self, AccountEvent, AddressCheck, Decision, Effects, Event, LinkBinding, Live, MailedLink,
    Need, Permission, Reason, Refusal, State, Transition,
};
use std::time::Duration;

use aster_forge_db::transaction::{Attempt, with_transaction_effects_retrying};
use aster_forge_mail::MailOutboxWake;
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
use crate::accounts::Held;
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
    /// Nothing is pending (a resend), or the pending change was asked for a confirmed address
    /// the account no longer has, so there is nothing to mail again: nothing written.
    NothingPending,
    /// The session ended, or (for a new address) the sign-in is not recent: confirm who you are
    /// (`AccountStore::reverify`, or sign in again through the external provider when
    /// [`AccountFlows::reverify_methods`](super::AccountFlows::reverify_methods) says the account
    /// has no in-place factor) or sign in again. Nothing written.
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
    /// The link was for the account's own address: it is proven now, unchanged, and no notice
    /// went out (#865). Nothing is pending any more.
    Proven,
    /// The new address was taken meanwhile: "choose another address". The link is spent and
    /// nothing is pending any more.
    ChooseAnother,
    /// "Link not valid": unknown, used, expired or superseded, another account's, or the account
    /// has another address or change pending now, or the product refuses the address now, or the
    /// confirmed address the change was asked from has moved meanwhile. One answer for all.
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
    /// account's allowance, the pending address, a link (target: the new address, bound to the
    /// account's confirmed address), and the new
    /// address's allowance. A free address gets the link ([`FlowMail::Link`] with
    /// [`MailFlow::EmailChange`]); another account's gets a notice ([`FlowMail::AddressInUse`])
    /// and never the secret; an address whose allowance is used up gets nothing. One answer,
    /// [`EmailChangeRequest::Sent`], for all three, and the same writes. The account's own
    /// address, unproven, gets a link to itself. Audited
    /// ([`AccountEvent::EmailChangeRequested`]). Nothing pending holds the address: another
    /// account may still take it until the change is confirmed.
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
        with_transaction_effects_retrying(
            &AuthConnection::new(inner.db()),
            &policy.delivery_retry(),
            || MailOutboxWake::new(inner.mail_wakeup.clone()),
            |Attempt { txn, effects, .. }| {
                Box::pin(inner.request_in(
                    txn,
                    proof,
                    Some((&address, own)),
                    &policy,
                    &origin,
                    context,
                    effects,
                ))
            },
            |error: &FlowError<H::Error>| error.is_retryable(|hook| inner.hooks.is_retryable(hook)),
        )
        .await
    }

    /// Mails the pending email change's link again (or its notice), as
    /// [`Self::request_email_change`] does for the pending address read under the lock, at any
    /// sign-in age: the same link while half its lifetime is left, a fresh one within the
    /// allowance once it has expired. A change whose binding — the confirmed address it was
    /// asked from, as its stored link carries it, live or not — no longer matches the account's
    /// address, or whose link carries no binding at all, has nothing to mail again:
    /// the answer is [`EmailChangeRequest::NothingPending`].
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
        with_transaction_effects_retrying(
            &AuthConnection::new(inner.db()),
            &policy.delivery_retry(),
            || MailOutboxWake::new(inner.mail_wakeup.clone()),
            |Attempt { txn, effects, .. }| {
                Box::pin(inner.request_in(txn, proof, None, &policy, &origin, context, effects))
            },
            |error: &FlowError<H::Error>| error.is_retryable(|hook| inner.hooks.is_retryable(hook)),
        )
        .await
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
        with_transaction_effects_retrying(
            &AuthConnection::new(inner.db()),
            &retry,
            || MailOutboxWake::new(inner.mail_wakeup.clone()),
            |Attempt { txn, effects, .. }| Box::pin(inner.cancel_in(txn, proof, context, effects)),
            |error: &FlowError<H::Error>| error.is_retryable(|hook| inner.hooks.is_retryable(hook)),
        )
        .await
    }

    /// Confirms an email change with its link `secret`, in a session of the account it is for
    /// (D1: opened anywhere else it changes nothing). Under the account's lock the link must be
    /// for the account's pending address and still carry the binding it was issued with — the
    /// confirmed address the change was asked from, which must still be the account's — the
    /// product must still admit it, and no other account
    /// may have it (a locking read). A link whose confirmed address has moved meanwhile is
    /// refused (`LinkNotValid`) and not consumed: nothing is spent, and the owner starts a new
    /// change. Then the address is the account's, proven now, nothing is
    /// pending, the change's allowance is cleared, the link is spent, the former address gets a
    /// notice ([`FlowMail::EmailChanged`]) and the change is audited
    /// ([`AccountEvent::EmailChanged`]). A link for the account's own address (asked for to
    /// prove it) proves it the same way without a change: [`EmailChangeConfirmation::Proven`],
    /// audited as [`AccountEvent::ProvenByEmailChange`], no notice (#865). The session version does not move: the password is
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
        let confirmed = with_transaction_effects_retrying(
            &AuthConnection::new(inner.db()),
            &retry,
            || MailOutboxWake::new(inner.mail_wakeup.clone()),
            |Attempt { txn, effects, .. }| {
                Box::pin(inner.confirm_in(txn, proof, &found, context, effects))
            },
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
    /// A request's (`Some`: the address, and whether it is the account's own) or a resend's
    /// (`None`: the pending one) transaction.
    #[expect(
        clippy::too_many_arguments,
        reason = "a request carries the transaction, proof, asked address, policy, origin, context and the transaction's wake"
    )]
    async fn request_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        proof: &SessionProof,
        asked: Option<(&NormalizedEmail, bool)>,
        policy: &FlowPolicy,
        origin: &PublicOrigin,
        context: &H::Context,
        wake: &mut MailOutboxWake,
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
        let (address, binding) = match asked {
            // A new address read before the lock is now the account's own: ask again.
            Some((address, false)) if address.as_str() == current => {
                return Ok(EmailChangeRequest::SignInAgain);
            }
            Some((address, true)) if address.as_str() != current => {
                return Ok(EmailChangeRequest::SignInAgain);
            }
            Some((address, _)) => (address.clone(), None),
            None => {
                let Some(address) = self.accounts.pending_email_in(held.held()).await? else {
                    return Ok(EmailChangeRequest::NothingPending);
                };
                // The pending change is bound to the confirmed address it was asked from
                // ([`Inner::send_in`] wrote it). Whether the stored link still carries that
                // binding — the address the account has now — is the fact the lifecycle
                // decides by: the record as it is stored, live or not, since a link that
                // expired is still the change's own to mail again.
                let subject = VerificationSubject::account_of(held.held().auth())?;
                let stored = self
                    .tokens
                    .stored_link_in(held.held().auth(), purpose(MailFlow::EmailChange), &subject)
                    .await?;
                let binding = if stored
                    .as_ref()
                    .and_then(VerificationTarget::binding)
                    .is_some_and(|binding| binding == current)
                {
                    LinkBinding::Current
                } else {
                    LinkBinding::Moved
                };
                (address, Some(binding))
            }
        };
        self.send_in(held, &address, binding, policy, origin, context, wake)
            .await
    }

    /// [`Event::RequestEmailChange`] (`event`) decided for the account `lock` holds in `state`,
    /// the product asked whether it admits the address when it needs it: the transition (one that
    /// stays at the stage it is applied at, `Effects::stay_at_stage`), or the refusal.
    async fn decide_request_in<'a>(
        &self,
        lock: &Held<'_>,
        state: State,
        mut event: Event<'a>,
    ) -> Result<Result<Transition<'a>, Refusal>, FlowError<H::Error>> {
        loop {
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
                // Applied at the allowance's stage (`Inner::execute_at`): checked now, before the
                // allowance is taken, so a transition bound to another stage writes nothing.
                Decision::Next(transition) if transition.effects.stay_at_stage() => {
                    return Ok(Ok(transition));
                }
                Decision::Refused(refusal) => return Ok(Err(refusal)),
                Decision::Next(_) | Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
            }
        }
    }

    /// The request's (`None`: the link binds the address as it asks) or a resend's (`Some`: what
    /// its stored link still binds) writes and mail, for `address`, under the session's lock.
    #[expect(
        clippy::too_many_arguments,
        reason = "a request carries the held session, address, binding, policy, origin, context and the transaction's wake"
    )]
    async fn send_in(
        &self,
        held: HeldSession<'_>,
        address: &NormalizedEmail,
        binding: Option<LinkBinding>,
        policy: &FlowPolicy,
        origin: &PublicOrigin,
        context: &H::Context,
        wake: &mut MailOutboxWake,
    ) -> Result<EmailChangeRequest, FlowError<H::Error>> {
        let lock = held.held();
        let own = lock.account().email() == address.as_str();
        let state = State::Live(Live::of(lock.account(), lock.locked_at()));
        let event = Event::RequestEmailChange {
            address,
            own,
            binding,
            admitted: None,
        };
        let pending = match self.decide_request_in(lock, state, event).await? {
            Ok(transition) => transition,
            Err(refusal) if refusal.reason == Reason::NothingToDo => {
                return Ok(EmailChangeRequest::SameAddress);
            }
            Err(refusal) if refusal.reason == Reason::NothingToMail => {
                return Ok(EmailChangeRequest::NothingPending);
            }
            Err(refusal) => {
                return self
                    .refused_request_in(held, state, refusal, context, wake)
                    .await;
            }
        };
        let mail = policy.email_change();
        let flow_purpose = purpose(MailFlow::EmailChange);
        let subject = VerificationSubject::account_of(held.held().auth())?;
        // The change is bound to the confirmed address it is asked from: confirming and
        // resending compare the binding with the account's address under the lock, so a change
        // of it by another path ends the change instead of moving the address again.
        let target = VerificationTarget::new(address.as_str())?
            .with_binding(lock.account().email().to_owned())?;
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
            allowance: mail.allowances.allowance(&plan),
        };
        let address_open = match self
            .take_allowances_in(cooling.auth(), &subject, address, &opens)
            .await?
        {
            Ok(open) => open,
            Err(retry_after) => return Ok(EmailChangeRequest::Limited { retry_after }),
        };
        let mut linking = cooling.advance::<Token>();
        // After the account's allowance, so a used-up one writes nothing.
        self.execute_at(&mut linking, &pending, context).await?;
        let account = linking.account().clone();
        let link = self
            .tokens
            .mail_link_in(linking.auth(), plan, mail.lifetime)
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
            // The change is composed in its request's transaction, outside a delivery: no profile.
            self.queue_mail_in(linking.auth(), &notice, None, context, wake)
                .await?;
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
            self.queue_mail_in(linking.auth(), &mail, None, context, wake)
                .await?;
        }
        self.audit_in(
            linking.auth(),
            &FlowAudit {
                event: AccountEvent::EmailChangeRequested,
                account: AuditedAccount::Live(&account),
                actor: None,
                mailing: Some(link.mailing()),
                #[cfg(feature = "external")]
                identity: None,
                key: &key,
            },
            context,
        )
        .await?;
        Ok(EmailChangeRequest::Sent)
    }

    /// A request refused with its audits: they are written, nothing else, and the answer is
    /// [`EmailChangeRequest::Refused`].
    async fn refused_request_in(
        &self,
        held: HeldSession<'_>,
        state: State,
        refusal: Refusal,
        context: &H::Context,
        wake: &mut MailOutboxWake,
    ) -> Result<EmailChangeRequest, FlowError<H::Error>> {
        let refused = Transition {
            state,
            effects: Effects {
                audits: refusal.audits,
                ..Effects::default()
            },
        };
        let Executed::Kept { .. } = self
            .execute_in(held.into_held(), None, refused, Some(context), wake)
            .await?
        else {
            return Err(FlowError::LifecycleMismatch);
        };
        Ok(EmailChangeRequest::Refused)
    }

    /// The request's allowances, in the `Cooldown` stage: the account's (`Err` with its wait
    /// when used up), then the address's, one slot kind whether the address is free or another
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
        wake: &mut MailOutboxWake,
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
            .execute_in(held, None, transition, Some(context), wake)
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
        wake: &mut MailOutboxWake,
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
        // The link is bound to the confirmed address it was asked from ([`Inner::send_in`] wrote
        // it): under the lock that binding must still be the account's address, or the change
        // confirms nothing — the refusal keeps the link and the pending change, and the owner
        // starts a new change.
        let asked_from = found
            .target()
            .and_then(VerificationTarget::binding)
            .is_some_and(|binding| binding == held.account().email());
        let address = pending
            .filter(|_| asked_from)
            .filter(|pending| target == Some(pending.as_str()));
        let state = State::Live(Live::of(held.account(), held.locked_at()));
        let mut event = Event::ConfirmEmailChange {
            link: MailedLink(found),
            address: address.as_ref(),
            admitted: None,
            check: None,
        };
        let mut checked = None;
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
                    // Both are canonical (`NormalizedEmail`): the pending address as the request
                    // stored it, the account's as every write stores it, compared as the unique
                    // key compares them.
                    let check = if address.as_str() == held.account().email() {
                        AddressCheck::Same
                    } else if self.accounts.address_taken_in(&held, address).await? {
                        AddressCheck::Taken
                    } else {
                        AddressCheck::Free
                    };
                    checked = Some(check);
                    ask.answer(check);
                }
                decision @ (Decision::Next(_) | Decision::Refused(_) | Decision::Need(_)) => {
                    break decision;
                }
            }
        };
        let (transition, answer) = match (decision, checked) {
            (Decision::Next(transition), Some(AddressCheck::Taken)) => {
                (transition, EmailChangeConfirmation::ChooseAnother)
            }
            (Decision::Next(transition), Some(AddressCheck::Same)) => {
                (transition, EmailChangeConfirmation::Proven)
            }
            (Decision::Next(transition), Some(AddressCheck::Free)) => {
                (transition, EmailChangeConfirmation::Changed)
            }
            (Decision::Next(_), None) | (Decision::Need(_), _) => {
                return Err(FlowError::LifecycleMismatch.into());
            }
            (Decision::Refused(refusal), _) => (
                Transition {
                    state,
                    effects: Effects {
                        audits: refusal.audits,
                        ..Effects::default()
                    },
                },
                EmailChangeConfirmation::LinkNotValid,
            ),
        };
        match self
            .execute_in(held, None, transition, Some(context), wake)
            .await
        {
            Ok(Executed::Kept { .. }) => Ok(answer),
            Ok(Executed::LinkGone) => Err(Abort::LinkGone),
            Err(FlowError::AddressTakenMeanwhile) => Err(Abort::Taken),
            Ok(Executed::Deleted(_) | Executed::Removed | Executed::Gone) => {
                Err(FlowError::LifecycleMismatch.into())
            }
            Err(error) => Err(error.into()),
        }
    }
}
