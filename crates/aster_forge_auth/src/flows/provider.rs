//! Accounts an external provider vouches for, for the external sign-in (`crate::external`):
//! [`AccountFlows::create_from_provider_in`] and [`AccountFlows::prove_through_provider_in`],
//! crate-private, so only the kernel, which judged the provider under its lock, calls them.

use crate::accounts::lifecycle::{
    self, AccountEvent, Decision, Event, Live, Reason, Standing, State, Write,
};
use aster_forge_mail::MailOutboxWake;
use aster_forge_utils::url::PublicOrigin;
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;

use super::AccountFlows;
use super::deliver::fresh_key;
use super::error::FlowError;
use super::hooks::{
    AccountHooks, AuditedAccount, ExternalStepMail, FlowAudit, FlowMail, IdentityAudit,
    MethodNotice,
};
use crate::AuthTxn;
use crate::accounts::{CreatedRow, Held, NewRow, RowStanding};
use crate::stage::{NoAccount, Open};
use crate::verification::LinkSecret;
use chrono::{DateTime, Utc};

/// How much a provider vouches for the address of an account it creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProviderEvidence {
    /// The provider is authoritative for the address's domain: the account starts proven.
    Authoritative,
    /// The provider reports the address verified: the account starts assumed (R10).
    Verified,
}

/// An account to create for an identity a provider reported, without a password.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ProviderAccount<'a> {
    /// The username, from the provider's claims.
    pub(crate) username: &'a Username,
    /// The address the provider reported.
    pub(crate) email: &'a NormalizedEmail,
    /// How much the provider vouches for it.
    pub(crate) evidence: ProviderEvidence,
    /// The provider's display name for the profile, if it reported one.
    pub(crate) display_name: Option<&'a str>,
}

/// What [`AccountFlows::create_from_provider_in`] did.
#[derive(Debug)]
#[must_use]
pub(crate) enum ProviderCreated<'t> {
    /// The new account, locked: proven or assumed, its profile written by
    /// [`AccountHooks::account_created_in`], the creation audited.
    Held(Held<'t>),
    /// The username is taken: nothing but its claim was written; try another.
    UsernameTaken(AuthTxn<'t, Open, NoAccount>),
    /// A live account has the address (a concurrent first sign-in created it, say): nothing but
    /// the name's claim was written, and the transaction goes on without an account.
    EmailTaken(AuthTxn<'t, Open, NoAccount>),
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Creates the account an external provider vouches for (`new`), without a password, in the
    /// external flows' transaction, as [`Event::CreateThroughProvider`] decides: assumed, then
    /// proven at once for [`ProviderEvidence::Authoritative`]; the product's profile row
    /// ([`AccountHooks::account_created_in`]); the audit
    /// ([`AccountEvent::CreatedThroughProvider`]).
    /// The external sign-in calls it, having judged the evidence under the provider's lock; the
    /// rest is written at the account stage (`Inner::execute_at`), right after the insert and
    /// before the sign-in takes the provider's lock again.
    ///
    /// # Errors
    ///
    /// A store's or the hook's error; return it so the transaction rolls back.
    pub(crate) async fn create_from_provider_in<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        new: ProviderAccount<'_>,
        context: &H::Context,
    ) -> Result<ProviderCreated<'t>, FlowError<H::Error>> {
        let inner = &self.inner;
        let mut event = Event::CreateThroughProvider {
            authoritative: new.evidence == ProviderEvidence::Authoritative,
            display_name: new.display_name,
            password_change: inner.policy().external_password_change(),
        };
        let Decision::Next(mut transition) = lifecycle::next(State::Absent, &mut event) else {
            return Err(FlowError::LifecycleMismatch);
        };
        // The first write is the insert, which gives the lock the rest is written under: the row
        // as `next` decided it.
        let Some(Write::Create {
            standing: Standing::Assumed,
            must_change_password,
            status,
        }) = transition.effects.writes.first().copied()
        else {
            return Err(FlowError::LifecycleMismatch);
        };
        transition.effects.writes.remove(0);
        // The rest goes at the account stage (`Inner::execute_at`): checked before the insert, so
        // a transition bound to another stage writes nothing.
        if !transition.effects.stay_at_stage() {
            return Err(FlowError::LifecycleMismatch);
        }
        let row = NewRow {
            username: new.username,
            email: new.email,
            password: None,
            standing: RowStanding::Assumed,
            must_change_password,
            status,
        };
        let mut held = match inner.accounts.create_row(auth, row).await? {
            CreatedRow::Held(created) => created.into_held(),
            CreatedRow::UsernameTaken(auth) => return Ok(ProviderCreated::UsernameTaken(auth)),
            CreatedRow::EmailTaken { taken, .. } => {
                return Ok(ProviderCreated::EmailTaken(taken.into_auth()));
            }
        };
        inner.execute_at(&mut held, &transition, context).await?;
        Ok(ProviderCreated::Held(held))
    }

    /// Proves the held account's address because a provider authoritative for it reported it in
    /// this sign-in's claims, equal to the address as read under the lock (the silent proof), as
    /// [`Event::ProveThroughProvider`] decides: proven now, audited
    /// ([`AccountEvent::ProvenThroughProvider`]),
    /// at the stage the sign-in holds it at (`Inner::execute_at`). Nothing when it is proven
    /// already.
    ///
    /// # Errors
    ///
    /// A store's or the hook's error; return it so the transaction rolls back.
    pub(crate) async fn prove_through_provider_in<S>(
        &self,
        held: &mut Held<'_, S>,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let state = State::Live(Live::of(held.account(), held.locked_at()));
        match lifecycle::next(state, &mut Event::ProveThroughProvider) {
            Decision::Next(transition) => self.inner.execute_at(held, &transition, context).await,
            // Proven already, or awaiting activation (which the sign-in refused before this).
            Decision::Refused(refusal)
                if matches!(
                    refusal.reason,
                    Reason::NothingToDo | Reason::AwaitsActivation
                ) =>
            {
                Ok(())
            }
            Decision::Refused(_) | Decision::Need(_) => Err(FlowError::LifecycleMismatch),
        }
    }
}

/// The external mail step's link to mail, for [`AccountFlows::mail_external_step_in`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct ExternalStep<'a> {
    /// The address it goes to and confirms.
    pub(crate) to: &'a NormalizedEmail,
    /// The public origin its URL points at, fixed at the request.
    pub(crate) origin: &'a PublicOrigin,
    /// The link's secret.
    pub(crate) link: &'a LinkSecret,
    /// When it stops working.
    pub(crate) expires_at: DateTime<Utc>,
    /// The provider's name, as the product labels it.
    pub(crate) provider: &'a str,
    /// The external account (its login, or its id).
    pub(crate) external_account: &'a str,
    /// The pending sign-in's public id, for the link's URL.
    pub(crate) pending: &'a str,
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Mails the external mail step's link (`step`) in the external flows' transaction, which
    /// holds no account: the product composes it ([`FlowMail::ExternalMailStep`]), Forge writes
    /// it to the outbox under its own key, replacing an unsent one. No audit: nobody is signed
    /// in. The create arms `wake`, the transaction's [`MailOutboxWake`], and the transaction's
    /// effects boundary wakes the dispatcher after the commit.
    ///
    /// # Errors
    ///
    /// The hook's or the outbox's error; return it so the transaction rolls back.
    pub(crate) async fn mail_external_step_in<S, W: crate::stage::Holder>(
        &self,
        txn: &AuthTxn<'_, S, W>,
        step: ExternalStep<'_>,
        context: &H::Context,
        wake: &mut MailOutboxWake,
    ) -> Result<(), FlowError<H::Error>> {
        let key = fresh_key("external_mail_step")?;
        let mail = FlowMail::ExternalMailStep(ExternalStepMail {
            to: step.to.as_str(),
            origin: step.origin,
            link: step.link,
            expires_at: step.expires_at,
            provider: step.provider,
            external_account: step.external_account,
            pending: step.pending,
            key: &key,
        });
        // No account yet: the external mail step composes with no profile.
        self.inner
            .queue_mail_in(txn, &mail, None, context, wake)
            .await
    }

    /// The held account just got an external provider's identity, on the link page: its notice
    /// ([`FlowMail::SignInMethodAdded`], a new way to sign in) and its audit
    /// ([`AccountEvent::IdentityLinked`], naming the identity). The notice's create arms
    /// `wake`, the transaction's [`MailOutboxWake`].
    ///
    /// # Errors
    ///
    /// The hook's or the outbox's error; return it so the transaction rolls back.
    pub(crate) async fn identity_linked_in<S>(
        &self,
        held: &Held<'_, S>,
        provider: &str,
        external_account: &str,
        identity: IdentityAudit<'_>,
        context: &H::Context,
        wake: &mut MailOutboxWake,
    ) -> Result<(), FlowError<H::Error>> {
        let key = fresh_key(AccountEvent::IdentityLinked.as_str())?;
        let notice = FlowMail::SignInMethodAdded(MethodNotice {
            account: held.account(),
            provider,
            external_account,
            key: &key,
        });
        self.inner
            .queue_mail_in(held.auth(), &notice, None, context, wake)
            .await?;
        self.inner
            .audit_in(
                held.auth(),
                &FlowAudit {
                    event: AccountEvent::IdentityLinked,
                    account: AuditedAccount::Live(held.account()),
                    actor: None,
                    mailing: None,
                    identity: Some(&identity),
                    key: &key,
                },
                context,
            )
            .await
    }

    /// The held account lost an external provider's identity, on its owner's request
    /// (`ExternalFlows::unlink_in`): its audit ([`AccountEvent::IdentityUnlinked`], naming the
    /// identity). No mail: the owner removed a way to sign in they had added.
    ///
    /// # Errors
    ///
    /// The hook's or the audit store's error; return it so the transaction rolls back.
    pub(crate) async fn identity_unlinked_in<S>(
        &self,
        held: &Held<'_, S>,
        identity: IdentityAudit<'_>,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let key = fresh_key(AccountEvent::IdentityUnlinked.as_str())?;
        self.inner
            .audit_in(
                held.auth(),
                &FlowAudit {
                    event: AccountEvent::IdentityUnlinked,
                    account: AuditedAccount::Live(held.account()),
                    actor: None,
                    mailing: None,
                    identity: Some(&identity),
                    key: &key,
                },
                context,
            )
            .await
    }
}
