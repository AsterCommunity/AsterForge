//! Accounts an external provider vouches for, for `aster_forge_external_auth`'s flows:
//! [`AccountFlows::create_from_provider_in`] and [`AccountFlows::prove_through_provider_in`].
//! Like `FirstFactor::provider`, both take the external flows' word: only
//! `ExternalFlows::finish_callback` should call them, under the provider's lock.

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;

use super::AccountFlows;
use super::deliver::fresh_key;
use super::error::FlowError;
use super::hooks::{AccountEvent, AccountHooks, ExternalStepMail, FlowMail, MethodNotice};
use crate::AuthTxn;
use crate::accounts::{Account, CreatedRow, EmailStanding, Held, NewRow, NewStanding};
use crate::stage::{NoAccount, Open};
use crate::verification::LinkSecret;
use chrono::{DateTime, Utc};

/// How much a provider vouches for the address of an account it creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderEvidence {
    /// The provider is authoritative for the address's domain: the account starts proven.
    Authoritative,
    /// The provider reports the address verified: the account starts assumed (R10).
    Verified,
}

/// An account to create for an identity a provider reported, without a password.
#[derive(Clone, Copy, Debug)]
pub struct ProviderAccount<'a> {
    /// The username, from the provider's claims.
    pub username: &'a Username,
    /// The address the provider reported.
    pub email: &'a NormalizedEmail,
    /// How much the provider vouches for it.
    pub evidence: ProviderEvidence,
    /// The provider's display name for the profile, if it reported one.
    pub display_name: Option<&'a str>,
}

/// What [`AccountFlows::create_from_provider_in`] did.
#[derive(Debug)]
#[must_use]
pub enum ProviderCreated<'t> {
    /// The new account, locked: proven or assumed, its profile written by
    /// [`AccountHooks::account_created_in`], the creation audited.
    Held(Held<'t>),
    /// The username is taken: nothing but its claim was written; try another.
    UsernameTaken(AuthTxn<'t, Open, NoAccount>),
    /// A live account has the address (a concurrent first sign-in created it, say): nothing but
    /// the name's claim was written, and the transaction goes on without an account.
    EmailTaken {
        /// The transaction.
        auth: AuthTxn<'t, Open, NoAccount>,
        /// The account that has the address, read with a shared lock in this transaction (it
        /// sees a row committed after the transaction's snapshot): the external flows judge the
        /// address with it again.
        owner: Account,
    },
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Creates the account an external provider vouches for (`new`), without a password, in the
    /// external flows' transaction: assumed, then proven at once for
    /// [`ProviderEvidence::Authoritative`]; the product's profile row
    /// ([`AccountHooks::account_created_in`]); the audit
    /// ([`AccountEvent::CreatedThroughProvider`]). **Only `ExternalFlows::finish_callback`
    /// should call it**, which judged the evidence under the provider's lock: this is the
    /// external flows' word, and the product owns that guarantee, as for `FirstFactor::provider`.
    ///
    /// # Errors
    ///
    /// A store's or the hook's error; return it so the transaction rolls back.
    pub async fn create_from_provider_in<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        new: ProviderAccount<'_>,
        context: &H::Context,
    ) -> Result<ProviderCreated<'t>, FlowError<H::Error>> {
        let inner = &self.inner;
        let row = NewRow {
            username: new.username,
            email: new.email,
            password: None,
            standing: NewStanding::Assumed,
            must_change_password: false,
        };
        let mut held = match inner.accounts.create_row(auth, row).await? {
            CreatedRow::Held(created) => created.into_held(),
            CreatedRow::UsernameTaken(auth) => return Ok(ProviderCreated::UsernameTaken(auth)),
            CreatedRow::EmailTaken(taken, owner) => {
                return Ok(ProviderCreated::EmailTaken {
                    auth: taken.into_auth(),
                    owner,
                });
            }
        };
        if new.evidence == ProviderEvidence::Authoritative {
            inner.accounts.prove_address_in(&mut held).await?;
        }
        let account = held.account().clone();
        inner
            .hooks
            .account_created_in(held.auth(), &account, new.display_name, context)
            .await
            .map_err(FlowError::Hook)?;
        inner
            .audit_owner_in(
                held.auth(),
                AccountEvent::CreatedThroughProvider,
                &account,
                context,
            )
            .await?;
        Ok(ProviderCreated::Held(held))
    }

    /// Proves the held account's address because a provider authoritative for it reported it in
    /// this sign-in's claims, equal to the address as read under the lock (the silent proof):
    /// proven now, audited ([`AccountEvent::ProvenThroughProvider`]). Nothing when it is proven
    /// already. **Only `ExternalFlows::finish_callback` should call it**, as for
    /// [`Self::create_from_provider_in`].
    ///
    /// # Errors
    ///
    /// A store's or the hook's error; return it so the transaction rolls back.
    pub async fn prove_through_provider_in<S>(
        &self,
        held: &mut Held<'_, S>,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        if matches!(held.account().standing(), EmailStanding::Proven { .. }) {
            return Ok(());
        }
        let inner = &self.inner;
        inner.accounts.prove_address_in(held).await?;
        let account = held.account().clone();
        inner
            .audit_owner_in(
                held.auth(),
                AccountEvent::ProvenThroughProvider,
                &account,
                context,
            )
            .await
    }
}

/// The external mail step's link to mail, for [`AccountFlows::mail_external_step_in`].
#[derive(Clone, Copy, Debug)]
pub struct ExternalStep<'a> {
    /// The address it goes to and confirms.
    pub to: &'a NormalizedEmail,
    /// The link's secret.
    pub link: &'a LinkSecret,
    /// When it stops working.
    pub expires_at: DateTime<Utc>,
    /// The provider's name, as the product labels it.
    pub provider: &'a str,
    /// The external account (its login, or its id).
    pub external_account: &'a str,
    /// The pending sign-in's public id, for the link's URL.
    pub pending: &'a str,
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Mails the external mail step's link (`step`) in the external flows' transaction, which
    /// holds no account: the product composes it ([`FlowMail::ExternalMailStep`]), Forge writes
    /// it to the outbox under its own key, replacing an unsent one. No audit: nobody is signed
    /// in. **Only `ExternalFlows::request_email_verification` should call it**, as for
    /// [`Self::create_from_provider_in`]. After the commit, wake the outbox's consumer.
    ///
    /// # Errors
    ///
    /// The hook's or the outbox's error; return it so the transaction rolls back.
    pub async fn mail_external_step_in<S, W>(
        &self,
        txn: &AuthTxn<'_, S, W>,
        step: ExternalStep<'_>,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let key = fresh_key("external_mail_step")?;
        let mail = FlowMail::ExternalMailStep(ExternalStepMail {
            to: step.to.as_str(),
            link: step.link,
            expires_at: step.expires_at,
            provider: step.provider,
            external_account: step.external_account,
            pending: step.pending,
            key: &key,
        });
        self.inner.queue_mail_in(txn, &mail, context).await
    }

    /// The held account just got an external provider's identity, on the link page: its notice
    /// ([`FlowMail::SignInMethodAdded`], a new way to sign in) and its audit
    /// ([`AccountEvent::IdentityLinked`]). **Only `ExternalFlows::complete_link` should call
    /// it.** After the commit, wake the outbox's consumer.
    ///
    /// # Errors
    ///
    /// The hook's or the outbox's error; return it so the transaction rolls back.
    pub async fn identity_linked_in<S>(
        &self,
        held: &Held<'_, S>,
        provider: &str,
        external_account: &str,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let key = fresh_key(AccountEvent::IdentityLinked.as_str())?;
        let notice = FlowMail::SignInMethodAdded(MethodNotice {
            account: held.account(),
            provider,
            external_account,
            key: &key,
        });
        self.inner
            .queue_mail_and_audit(
                held,
                &notice,
                AccountEvent::IdentityLinked,
                false,
                context,
                None,
            )
            .await
    }
}
