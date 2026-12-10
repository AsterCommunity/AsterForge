//! Accounts an external provider vouches for, for `aster_forge_external_auth`'s flows:
//! [`AccountFlows::create_from_provider_in`] and [`AccountFlows::prove_through_provider_in`].
//! Like `FirstFactor::provider`, both take the external flows' word: only
//! `ExternalFlows::finish_callback` should call them, under the provider's lock.

use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::username::Username;

use super::AccountFlows;
use super::deliver::fresh_key;
use super::error::FlowError;
use super::hooks::{
    AccountEvent, AccountHooks, Admission, ExternalStepMail, FlowMail, MethodNotice,
};
use super::steps::{AdminSteps, ClaimKind, ClaimMethod, StepEvent};
use crate::AuthTxn;
use crate::accounts::{Account, CreatedRow, EmailStanding, Held, NewRow};
use crate::stage::{Flow, Identity, NoAccount, Open, Provider};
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

impl<H: AccountHooks, S: AdminSteps<H>> AccountFlows<H, S> {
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
            standing: EmailStanding::Assumed,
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
    pub async fn prove_through_provider_in<T>(
        &self,
        held: &mut Held<'_, T>,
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

impl<H: AccountHooks, S: AdminSteps<H>> AccountFlows<H, S> {
    /// Mails the external mail step's link (`step`) in the external flows' transaction, which
    /// holds no account: the product composes it ([`FlowMail::ExternalMailStep`]), Forge writes
    /// it to the outbox under its own key, replacing an unsent one. No audit: nobody is signed
    /// in. **Only `ExternalFlows::request_email_verification` should call it**, as for
    /// [`Self::create_from_provider_in`]. After the commit, wake the outbox's consumer.
    ///
    /// # Errors
    ///
    /// The hook's or the outbox's error; return it so the transaction rolls back.
    pub async fn mail_external_step_in<T, W>(
        &self,
        txn: &AuthTxn<'_, T, W>,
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
    pub async fn identity_linked_in<T>(
        &self,
        held: &Held<'_, T>,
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

/// What [`AccountFlows::create_prepared_in`] did.
#[derive(Debug)]
#[must_use = "the account stays locked until the transaction ends"]
pub enum PreparedCreated<'t> {
    /// Created awaiting its claim, its prepared sign-in written: locked, for the product's profile
    /// row (its role) in the same transaction.
    Held(Held<'t, Identity>),
    /// Another account (live or deleted) or a registration has the name: nothing written.
    UsernameTaken,
    /// Another live account has the address: nothing written.
    EmailTaken,
}

impl<H: AccountHooks, S: AdminSteps<H>> AccountFlows<H, S> {
    /// An account prepared in advance by an administrator (design §2.7): created awaiting its
    /// claim by `method`, without a password, its preparation written by the flows' steps under
    /// the provider's exclusive lock, with the method checked there (unworkable:
    /// [`FlowError::ClaimUnworkable`], rolled back; with [`NoSteps`](super::NoSteps), always). The
    /// product answers its form first (`aster_forge_external_auth`'s
    /// `ExternalFlows::claim_method_workable`), decides who may prepare, sets the profile on the
    /// returned lock (the role: [`ClaimKind`]'s rule), and audits the creation as it audits its
    /// other administrative creations.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error, or [`FlowError::ClaimUnworkable`]; return it so the
    /// transaction rolls back.
    pub async fn create_prepared_in<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        username: &Username,
        email: &NormalizedEmail,
        method: ClaimMethod<'_>,
    ) -> Result<PreparedCreated<'t>, FlowError<H::Error>> {
        let steps = &*self.steps;
        let new = NewRow {
            username,
            email,
            password: None,
            standing: EmailStanding::AwaitingClaim,
            must_change_password: false,
        };
        let held = match self.inner.accounts.create_row(auth, new).await? {
            CreatedRow::Held(created) => created.into_held(),
            CreatedRow::UsernameTaken(_) => return Ok(PreparedCreated::UsernameTaken),
            CreatedRow::EmailTaken(..) => return Ok(PreparedCreated::EmailTaken),
        };
        let flow = held.advance::<Flow>();
        steps
            .at_flow(flow.auth(), flow.account(), StepEvent::Prepared(method))
            .await?;
        let provider = flow.advance::<Provider>();
        if !steps
            .at_provider(
                provider.auth(),
                provider.account(),
                StepEvent::Prepared(method),
            )
            .await?
        {
            return Err(FlowError::ClaimUnworkable);
        }
        Ok(PreparedCreated::Held(provider.advance()))
    }

    /// The claim of the held account, which awaits one, by `kind` (design §2.7): the product's
    /// [`AccountHooks::admits_in`] with [`Admission::Claim`] decides on the locked profile
    /// (`None`: refused, nothing written); then the address assumed, or proven when `proven`
    /// (the claims are authoritative for it), and the session version moved. **Only
    /// `ExternalFlows`' callback should call it**: it re-checks the provider under its lock,
    /// links the identity, removes the prepared sign-in and then calls [`Self::claimed_in`], in
    /// the same transaction.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; return it so the transaction rolls back.
    pub async fn claim_in<'t>(
        &self,
        mut held: Held<'t>,
        kind: ClaimKind,
        proven: bool,
    ) -> Result<Option<Held<'t>>, FlowError<H::Error>> {
        let inner = &self.inner;
        let account = held.account().clone();
        if !matches!(account.standing(), EmailStanding::AwaitingClaim) {
            return Ok(None);
        }
        let Some(profile) = inner
            .hooks
            .lock_profile_in(held.auth(), &account)
            .await
            .map_err(FlowError::Hook)?
        else {
            return Ok(None);
        };
        if !inner
            .hooks
            .admits_in(held.auth(), &account, &profile, Admission::Claim(kind))
            .await
            .map_err(FlowError::Hook)?
        {
            return Ok(None);
        }
        if proven {
            inner.accounts.prove_address_in(&mut held).await?;
        } else {
            inner.accounts.claim_assumed_in(&mut held).await?;
        }
        inner.accounts.bump_session_version(&mut held).await?;
        Ok(Some(held))
    }

    /// The claim's notice ([`FlowMail::AccountClaimed`], naming the provider `provider` and the
    /// external account `external_account`) and audit ([`AccountEvent::Claimed`]), after
    /// [`Self::claim_in`] and the link. **Only `ExternalFlows`' callback should call it.** After
    /// the commit, wake the outbox's consumer.
    ///
    /// # Errors
    ///
    /// The hook's or the outbox's error; return it so the transaction rolls back.
    pub async fn claimed_in<T>(
        &self,
        held: &Held<'_, T>,
        provider: &str,
        external_account: &str,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let key = fresh_key(AccountEvent::Claimed.as_str())?;
        let notice = FlowMail::AccountClaimed(MethodNotice {
            account: held.account(),
            provider,
            external_account,
            key: &key,
        });
        self.inner
            .queue_mail_and_audit(held, &notice, AccountEvent::Claimed, false, context, None)
            .await
    }
}
