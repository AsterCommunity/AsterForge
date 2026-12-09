//! Registration's part of the flows: what the registration transaction writes, and the one mail
//! it queues after the commit, the same for a free address and a taken one.

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::login::LoginIdentifier;

use super::AccountFlows;
use super::error::FlowError;
use super::hooks::{AccountHooks, MailFlow};
use super::queue::Target;
use crate::accounts::{AccountStatus, EmailStanding, NewlyCreated, TakenAddress};

/// The mail a registration queues once its transaction committed: the new account's activation
/// mail, or the notice to the owner of the address it tried. Both answer alike ("check your
/// mail"); queue it with [`AccountFlows::queue_registration_mail`]. `Debug` shows neither the
/// account nor the address.
#[must_use = "queue it after the commit with `AccountFlows::queue_registration_mail`"]
pub struct RegistrationMail {
    flow: MailFlow,
    target: Target,
}

impl std::fmt::Debug for RegistrationMail {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegistrationMail")
            .finish_non_exhaustive()
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// The activation mail of an account the registration transaction just created awaiting
    /// activation ([`Created::Held`](crate::accounts::Created::Held)): nothing is written, and
    /// the mail is queued after the commit. Only `AccountStore::create` gives a
    /// [`NewlyCreated`], so an older account cannot be given one.
    ///
    /// # Errors
    ///
    /// [`FlowError::Disabled`] while password sign-in is off: there is no local registration
    /// then (activating takes the password, D1). [`FlowError::NotAwaitingActivation`] for an
    /// account created otherwise (activation off): there is nothing to mail.
    pub fn activation_mail(
        &self,
        created: &NewlyCreated<'_>,
    ) -> Result<RegistrationMail, FlowError<H::Error>> {
        if !self.inner.policy().takes(MailFlow::Activation) {
            return Err(FlowError::Disabled);
        }
        let account = created.account();
        if account.status() != AccountStatus::Active
            || !matches!(account.standing(), EmailStanding::AwaitingActivation)
        {
            return Err(FlowError::NotAwaitingActivation);
        }
        Ok(RegistrationMail {
            flow: MailFlow::Activation,
            target: Target::Account(account.id()),
        })
    }

    /// Holds the username of a registration whose address a live account has
    /// ([`Created::EmailTaken`](crate::accounts::Created::EmailTaken)), in its transaction, for
    /// the activation link's lifetime: one write, where a registration with a free address
    /// writes its account. Registering the name again answers "username taken" in both cases
    /// until the hold expires. Answer it as registered, and queue the notice to the address's
    /// owner after the commit.
    ///
    /// # Errors
    ///
    /// [`FlowError::Disabled`] while password sign-in is off, before anything is written (answer
    /// "already in use" then: without activation the address is not hidden);
    /// [`FlowError::Accounts`] when the write failed. Return it, so the transaction rolls back.
    pub async fn hold_taken_address_in(
        &self,
        taken: TakenAddress<'_>,
    ) -> Result<RegistrationMail, FlowError<H::Error>> {
        let policy = self.inner.policy();
        let Some(activation) = policy
            .mail(MailFlow::Activation)
            .filter(|_| policy.takes(MailFlow::AddressTaken))
        else {
            return Err(FlowError::Disabled);
        };
        let email: NormalizedEmail = self
            .inner
            .accounts
            .hold_in(
                taken,
                std::time::Duration::from_secs(activation.lifetime().ttl().get::<u64>()),
            )
            .await?;
        Ok(RegistrationMail {
            flow: MailFlow::AddressTaken,
            target: Target::Login(LoginIdentifier::Email(email)),
        })
    }

    /// Queues a registration's mail, after its transaction committed: no database work, no
    /// `await`, and no answer, so a free address and a taken one are answered alike. A mail
    /// refused because no worker runs or the queue is full is lost, logged (an ERROR, or a WARN,
    /// once per episode) and counted like any refused request: the account waits for "send the
    /// activation mail again", and the owner of a taken address is not told.
    pub fn queue_registration_mail(&self, mail: RegistrationMail, context: H::Context) {
        let flow = mail.flow;
        if !self.enqueue(flow, mail.target, context) {
            aster_forge_logging::debug!(flow = flow.as_str(), "registration mail lost");
        }
    }
}
