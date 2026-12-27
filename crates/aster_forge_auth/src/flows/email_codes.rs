//! Email codes as a second factor (feature `mfa`, design §3.4): whether a sign-in's account has
//! them ([`AccountFlows::email_codes_in`], for `MfaStore::second_factor_in`), and mailing one
//! ([`AccountFlows::send_email_code_in`]).

use crate::accounts::lifecycle::{self, AccountEvent, Event, Live, State};
use std::time::Duration;

use aster_forge_mail::MailOutboxWake;
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};

use super::AccountFlows;
use super::deliver::fresh_key;
use super::error::FlowError;
use super::hooks::{AccountHooks, AuditedAccount, CodeMail, FlowAudit, FlowMail};
use super::policy::EMAIL_CODE;
use crate::Precedes;
use crate::accounts::{Account, AccountStoreError, CorruptValue, EmailStanding};
use crate::sign_in::{Continued, EmailCodes, Offered, PendingSignIn, ProofAudit, SignInPurpose};
use crate::stage::{Cooldown, Flow, Mfa, Token};
use crate::verification::{
    AllowanceDecision, CooldownSubject, VerificationSubject, VerificationTarget,
};
use aster_forge_audit::AuditLogCreate;

/// What [`AccountFlows::send_email_code_in`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum EmailCodeSend {
    /// A new code is in the outbox, to the account's address; any code mailed before it no longer
    /// works, and an unsent mail of one is superseded. The transaction's `MailOutboxWake` wakes
    /// the outbox's dispatcher after the commit.
    Sent {
        /// When the code stops working.
        expires_at: DateTime<Utc>,
    },
    /// The account's or its address's allowance is used up: nothing was written. Answer `429`.
    Limited {
        /// How long until a code can be mailed.
        retry_after: Duration,
    },
    /// Email codes are no second factor of this account (its address is not assumed or proven,
    /// or the product's `email_code_factor_in` says no): nothing was written. Offer only the
    /// account's other factors.
    NotOffered,
    /// This sign-in's email-code attempts are used up, across every code mailed for it: no code
    /// is mailed, and only a new sign-in (the first factor again) gets one. The allowance slot of
    /// the request is taken.
    SignInAgain,
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Whether email codes are a second factor of `pending`'s account, for
    /// `MfaStore::second_factor_in`: for a new session or a continued sign-in (never a
    /// confirmation in place), of an account whose address is assumed or proven (never unchecked
    /// or awaiting: a code is only mailed to an address someone vouched for), when the product's
    /// [`AccountHooks::email_code_factor_in`] says so. Read under the account's lock, before the
    /// step, with the sign-in as the product holds it. It is the only way to the `EmailCodes` the step takes, so the
    /// step always runs with the product's answer: a product without email codes returns `false`
    /// from the hook.
    ///
    /// Offered for an account whose address is assumed, it carries the audit of the proof an
    /// accepted code makes ([`Event::ProveByEmailCode`], [`AccountEvent::ProvenByEmailCode`]),
    /// composed now by [`AccountHooks::flow_audit`] with `context` from the account as locked
    /// here (its address still assumed), and written, dated by the audit store, only when a code
    /// passes the step and proves the address.
    ///
    /// ```ignore
    /// let email_codes = flows.email_codes_in(&pending, &context).await?;
    /// let decision = mfa
    ///     .second_factor_in(pending, input, &budget, &email_codes)
    ///     .await?;
    /// ```
    ///
    /// # Errors
    ///
    /// [`FlowError::Hook`] when a hook failed, [`FlowError::DeliveryKey`] when the proof's audit
    /// key could not be made; return it so the transaction rolls back.
    pub async fn email_codes_in<S: Precedes<Mfa>, P: SignInPurpose>(
        &self,
        pending: &PendingSignIn<'_, S, P>,
        context: &H::Context,
    ) -> Result<EmailCodes<'_>, FlowError<H::Error>> {
        let (id, sign_in) = (pending.account().id(), pending.id());
        if !PendingSignIn::<'_, S, P>::takes_email_codes()
            || !self.has_email_codes_in(pending).await?
        {
            return Ok(EmailCodes::not_offered(id, sign_in));
        }
        let inner = &self.inner;
        let account = pending.account();
        let state = State::Live(Live::of(account, pending.locked_at()));
        let proof = if lifecycle::preview(state, &Event::ProveByEmailCode) {
            let key = fresh_key(AccountEvent::ProvenByEmailCode.as_str())?;
            let audit = FlowAudit {
                event: AccountEvent::ProvenByEmailCode,
                account: AuditedAccount::Live(account),
                actor: None,
                mailing: None,
                #[cfg(feature = "external")]
                identity: None,
                key: &key,
            };
            match inner
                .hooks
                .flow_audit(&audit, context)
                .map_err(FlowError::Hook)?
            {
                Some(row) => ProofAudit::Entry(AuditLogCreate {
                    idempotency_key: key.clone(),
                    ..row
                }),
                None => ProofAudit::NotAudited,
            }
        } else {
            ProofAudit::NoProof
        };
        Ok(EmailCodes::offer(
            id,
            sign_in,
            Offered {
                tokens: &inner.tokens,
                accounts: &inner.accounts,
                audit: &inner.audit,
                proof,
            },
        ))
    }

    /// Mails a code for the continued sign-in `pending` to its account's address, in the
    /// product's transaction. Only a continued sign-in takes one: the client brings its pending
    /// sign-in's token (the `__Host-` cookie), so a new first factor alone never mails a code: when email codes are a second factor of the account
    /// ([`Self::email_codes_in`]), within the allowance of the account and of its address
    /// ([`EmailCodePolicy`](super::EmailCodePolicy), one decision for both: either used up writes
    /// nothing), a new code of [`EMAIL_CODE`] whose target is the address (the one it can prove)
    /// and this pending sign-in, replacing any earlier one and keeping the attempts the one it
    /// replaces had left for this sign-in ([`EmailCodeSend::SignInAgain`] when none are); its mail ([`FlowMail::EmailCode`], superseding an unsent one)
    /// and its audit ([`AccountEvent::EmailCodeSent`]). Mailing a code does not complete the
    /// sign-in: the code is then given to the second-factor step. `wake` is the product
    /// transaction's [`MailOutboxWake`]: the code's create arms it, and the transaction's effects
    /// boundary wakes the dispatcher after the commit.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; return it so the transaction rolls back.
    pub async fn send_email_code_in(
        &self,
        pending: PendingSignIn<'_, Flow, Continued>,
        context: &H::Context,
        wake: &mut MailOutboxWake,
    ) -> Result<EmailCodeSend, FlowError<H::Error>> {
        if !self.has_email_codes_in(&pending).await? {
            return Ok(EmailCodeSend::NotOffered);
        }
        let inner = &self.inner;
        let pending_row = pending.pending_id().to_owned();
        let held = pending.into_held();
        let account = held.account().clone();
        let address = address_of(&account)?;
        let subject = VerificationSubject::account_of(held.auth())?;
        let cooling = held.advance::<Cooldown>();
        let policy = inner.policy();
        let codes = policy.email_codes();
        if let AllowanceDecision::UsedUp { retry_after } = inner
            .cooldowns
            .try_take_in(
                cooling.auth(),
                &EMAIL_CODE,
                &[
                    CooldownSubject::Subject(&subject),
                    CooldownSubject::Address(&address),
                ],
                codes.allowance(),
            )
            .await?
        {
            return Ok(EmailCodeSend::Limited { retry_after });
        }
        let token = cooling.advance::<Token>();
        // Bound to this pending sign-in: it passes only this sign-in's step, and a code mailed
        // again for it keeps the attempts the one it replaces had left.
        let target = VerificationTarget::new(address.as_str())?.with_binding(pending_row)?;
        let Some(issued) = inner
            .tokens
            .reissue_code_in(token.auth(), &EMAIL_CODE, &subject, &target, codes.code())
            .await?
        else {
            return Ok(EmailCodeSend::SignInAgain);
        };
        let key = fresh_key(AccountEvent::EmailCodeSent.as_str())?;
        let mail = FlowMail::EmailCode(CodeMail {
            account: &account,
            code: issued.code(),
            expires_at: issued.expires_at(),
            key: &key,
        });
        // A sign-in's code is composed outside a delivery: no profile.
        inner
            .queue_mail_in(token.auth(), &mail, None, context, wake)
            .await?;
        inner
            .audit_in(
                token.auth(),
                &FlowAudit {
                    event: AccountEvent::EmailCodeSent,
                    account: AuditedAccount::Live(&account),
                    actor: None,
                    mailing: None,
                    #[cfg(feature = "external")]
                    identity: None,
                    key: &key,
                },
                context,
            )
            .await?;
        Ok(EmailCodeSend::Sent {
            expires_at: issued.expires_at(),
        })
    }

    /// Whether email codes are a second factor of `pending`'s account: an address someone vouched
    /// for, and the product's word.
    async fn has_email_codes_in<S, P: SignInPurpose>(
        &self,
        pending: &PendingSignIn<'_, S, P>,
    ) -> Result<bool, FlowError<H::Error>> {
        let account = pending.account();
        if !matches!(
            account.standing(),
            EmailStanding::Assumed | EmailStanding::Proven { .. }
        ) {
            return Ok(false);
        }
        self.inner
            .hooks
            .email_code_factor_in(pending.auth().transaction(), account)
            .await
            .map_err(FlowError::Hook)
    }
}

/// The account's address in its canonical form, as the allowance keys it.
fn address_of<E>(account: &Account) -> Result<NormalizedEmail, FlowError<E>> {
    NormalizedEmail::parse(account.email()).map_err(|error| {
        FlowError::from(AccountStoreError::CorruptRow {
            account: account.id(),
            column: "email",
            problem: CorruptValue::Address(error),
        })
    })
}
