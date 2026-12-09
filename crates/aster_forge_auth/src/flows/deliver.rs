//! One deferred request, in one transaction: the account under its lock, the product's profile
//! and admission, the allowance, the link, the mail and the audit.

use aster_forge_db::retry::RetryConfig;
use aster_forge_db::transaction::{Attempt, with_transaction_retry};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::login::LoginIdentifier;

use super::Inner;
use super::error::FlowError;
use super::hooks::{AccountEvent, AccountHooks, FlowMail, LinkMail, MailFlow};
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
/// unproven or proven; an activation mail for one awaiting activation; the taken-address notice
/// for any live account (its owner should know, whatever the account's state). A reset or an
/// activation is never for a disabled account or one awaiting a claim.
fn eligible(flow: MailFlow, account: &Account) -> bool {
    match flow {
        MailFlow::AddressTaken => true,
        MailFlow::PasswordReset => {
            account.status() == AccountStatus::Active
                && !matches!(account.standing(), EmailStanding::AwaitingClaim)
        }
        MailFlow::Activation => {
            account.status() == AccountStatus::Active
                && matches!(account.standing(), EmailStanding::AwaitingActivation)
        }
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
            Err(error) => aster_forge_logging::warn!(
                flow = flow.as_str(),
                error = &error as &dyn std::error::Error,
                "account flow request dropped"
            ),
        }
    }

    async fn decide(&self, request: &Request<H::Context>) -> Result<Outcome, FlowError<H::Error>> {
        let policy = self.policy();
        if !policy.takes(request.flow) {
            return Ok(Outcome::Disabled);
        }
        // Look up outside, lock first inside.
        let found = match &request.target {
            Target::Account(id) => self.accounts.find_in(self.db(), *id).await?,
            Target::Login(identifier) => self
                .accounts
                .find_any_login_in(self.db(), identifier)
                .await?
                .map(|login| login.account().clone()),
        };
        let Some(found) = found else {
            return Ok(Outcome::Unknown);
        };
        // An account past its registration window awaits its removal, which waits for the
        // account's lock: refused before the lock, so asking for its link cannot hold the removal
        // up. Judged again under the lock below.
        if request.flow == MailFlow::Activation && self.accounts.window_ended_unlocked(&found)? {
            return Ok(Outcome::NotEligible);
        }
        let id = found.id();
        with_transaction_retry(
            &AuthConnection::new(self.db()),
            &RetryConfig::deadlock(),
            |Attempt { txn, .. }| Box::pin(self.attempt(txn, id, request, &policy)),
            |error: &FlowError<H::Error>| error.is_retryable(|hook| self.hooks.is_retryable(hook)),
        )
        .await
    }

    async fn attempt(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        id: AccountId,
        request: &Request<H::Context>,
        policy: &FlowPolicy,
    ) -> Result<Outcome, FlowError<H::Error>> {
        let flow = request.flow;
        let AccountLock::Held(held) = self.accounts.lock(auth, id).await? else {
            return Ok(Outcome::Unknown);
        };
        let account = held.account().clone();
        if let Target::Login(identifier) = &request.target
            && !still_named(identifier, &account)
        {
            return Ok(Outcome::Unknown);
        }
        // An account whose registration window passed awaits its removal: no more links.
        if !eligible(flow, &account)
            || (flow == MailFlow::Activation && AccountStore::window_passed(&held))
        {
            return Ok(Outcome::NotEligible);
        }
        let hooks = &self.hooks;
        let Some(profile) = hooks
            .lock_profile_in(held.auth(), &account)
            .await
            .map_err(FlowError::Hook)?
        else {
            return Ok(Outcome::NoProfile);
        };
        if !hooks
            .admits_in(held.auth(), &account, &profile, flow)
            .await
            .map_err(FlowError::Hook)?
        {
            return Ok(Outcome::NotAdmitted);
        }
        let mailed = match policy.mail(flow) {
            Some(mail) => self.mail_link_in(held, flow, mail).await?,
            None => self
                .notice_in(held, policy)
                .await?
                .map(|token| (token, false)),
        };
        let Some((token, repeat)) = mailed else {
            return Ok(Outcome::AllowanceUsedUp);
        };
        hooks
            .record_in(
                token.auth(),
                &account,
                AccountEvent::mailed(flow),
                &request.context,
            )
            .await
            .map_err(FlowError::Hook)?;
        Ok(Outcome::Mailed { repeat })
    }

    /// The taken-address notice: the owner's address allowance
    /// ([`ADDRESS_TAKEN_NOTICE`](super::ADDRESS_TAKEN_NOTICE), its
    /// own, never the account's activation mail), then the mail. `None` when it is used up.
    async fn notice_in<'t>(
        &self,
        held: Held<'t>,
        policy: &FlowPolicy,
    ) -> Result<Option<Held<'t, Token>>, FlowError<H::Error>> {
        let account = held.account().clone();
        let address =
            NormalizedEmail::parse(account.email()).map_err(|_| AccountStoreError::CorruptRow {
                account: account.id(),
                column: "email",
            })?;
        let cooling = held.advance::<Cooldown>();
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
        self.hooks
            .send_mail_in(token.auth(), FlowMail::AddressTaken(&account))
            .await
            .map_err(FlowError::Hook)?;
        Ok(Some(token))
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
    /// account, mails the link and hands it to the product. `None` when the allowance is used
    /// up, with nothing written.
    async fn mail_link_in<'t>(
        &self,
        held: Held<'t>,
        flow: MailFlow,
        mail: &MailPolicy,
    ) -> Result<Option<(Held<'t, Token>, bool)>, FlowError<H::Error>> {
        let account = held.account().clone();
        let purpose = purpose(flow);
        let subject = VerificationSubject::account_of(held.auth())?;
        let target = VerificationTarget::new(account.email())?;
        let plan = self
            .tokens
            .plan_link_in(held.auth(), purpose, &subject, Some(&target))
            .await?;
        let cooling = held.advance::<Cooldown>();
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
        let link = self
            .tokens
            .mail_link_in(
                token.auth(),
                plan,
                Self::link_lifetime(flow, mail, &account),
            )
            .await?;
        let repeat = link.is_repeat();
        self.hooks
            .send_mail_in(
                token.auth(),
                FlowMail::Link(LinkMail {
                    flow,
                    account: &account,
                    link: link.secret(),
                    expires_at: link.expires_at(),
                    repeat,
                }),
            )
            .await
            .map_err(FlowError::Hook)?;
        Ok(Some((token, repeat)))
    }
}
