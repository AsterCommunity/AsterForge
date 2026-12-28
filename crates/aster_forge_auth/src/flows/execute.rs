//! The executor: the only code that writes what the lifecycle decided ([`Effects`], a
//! refusal's audits), but for the email-code step of a sign-in, which has none and applies its
//! proof under the same check as [`Inner::execute_at`] (`Effects::stay_at_stage`). It runs the
//! effects stage by stage in the lock order, as [`Effects`] lays them out, so no transition can
//! write out of order.

use std::future::Future;

use aster_forge_mail::MailOutboxWake;

use super::Inner;
use super::admin::remove_second_factors_in;
use super::deliver::fresh_key;
use super::error::FlowError;
use super::hooks::{
    AccountHooks, AddressNotice, AuditedAccount, FlowAudit, FlowMail, MailFlow, NoticeMail,
};
use super::policy::purpose;
use super::purge::AccountPurge;

use crate::accounts::lifecycle::{
    AccountEvent, AdminAction, Allowances, DeletedName, Effects, End, FactorRemoval, Hook, Links,
    Live, MailedLink, Notice, Purge, Purpose, Refusal, Sessions, State, Transition,
};
use crate::accounts::{
    AccountStore, AddressWrite, AdminActor, DeletedAccount, DeletedAdminHeld, Held, NewAccount,
};
use crate::sessions::{HeldSession, IssuedSession, Sessions as SessionStore};
use crate::stage::{Cooldown, Identity, Mfa, NoAccount, Open, Token};
use crate::tokens::TokenLifetimes;
use crate::verification::{CooldownSubject, VerificationPurpose, VerificationSubject};
use crate::{AccountId, AuthTxn};

/// How far the stages up to the links got.
pub(super) enum Reached<'t> {
    /// The account stays, locked at the last stage.
    Identity(Held<'t, Identity>),
    /// The account's row was deleted for good.
    Removed,
    /// The account's row was found gone: nothing written after the links.
    Gone,
    /// The link the event came by was spent meanwhile: roll back.
    LinkGone,
}

/// What executing a transition left.
#[derive(Debug)]
pub(super) enum Executed<'t> {
    /// The account stays, locked at the last stage.
    Kept {
        held: Held<'t, Identity>,
        /// Whether a notice was written to the outbox.
        mailed: bool,
    },
    /// The account was marked deleted: what is left of it.
    Deleted(DeletedAccount),
    /// The account's row was deleted for good.
    Removed,
    /// The account's row was found gone: nothing written after the links.
    Gone,
    /// The link the event came by was spent meanwhile ([`Effects::spend_link`]): nothing after
    /// it was written, and the transaction must roll back what was.
    LinkGone,
}

impl<H: AccountHooks> Inner<H> {
    /// Writes `run` for the account `held` locks, `actor` acting (audited as such), stage by
    /// stage, and checks the account is then in the state the decision named. `context` is the
    /// product's, for the audits and their notices; `None` where the flow has none (the upkeep's
    /// removal), which then audits nothing.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; [`FlowError::LifecycleMismatch`] for an audit without a
    /// context, a session to carry over ([`Sessions::CarryOver`]: no session is held here, see
    /// [`Self::execute_session_in`]), or an account the writes left in another state than the
    /// decision's.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub(super) fn execute_in<'f, 't: 'f>(
        &'f self,
        mut held: Held<'t>,
        actor: Option<AccountId>,
        transition: Transition<'f>,
        context: Option<&'f H::Context>,
        wake: &'f mut MailOutboxWake,
    ) -> impl Future<Output = Result<Executed<'t>, FlowError<H::Error>>> + 'f {
        // A plain `fn` around an `async move` block, as `finish_in`.
        async move {
            if transition.effects.sessions == Some(Sessions::CarryOver) {
                return Err(FlowError::LifecycleMismatch);
            }
            // The account stage in a block, so its locks and the address are gone from this future
            // before the rest's await.
            let rest = {
                let former = held.account().email().to_owned();
                self.write_account_in(&mut held, &transition.effects)
                    .await?;
                let mut mfa: Held<'t, Mfa> = held.advance();
                if transition.effects.second_factors == FactorRemoval::Remove {
                    remove_second_factors_in(&self.second_factors, &mut mfa).await?;
                }
                let reached = self
                    .through_links_in(mfa, &transition.effects, transition.state)
                    .await?;
                match reached {
                    Reached::Identity(identity) => {
                        self.finish_in(identity, actor, former, transition, context, wake)
                    }
                    Reached::Removed => return Ok(Executed::Removed),
                    Reached::Gone => return Ok(Executed::Gone),
                    Reached::LinkGone => return Ok(Executed::LinkGone),
                }
            };
            rest.await
        }
    }

    /// Writes `run`, decided for an event the account's owner made in the session `held` holds:
    /// as [`Self::execute_in`] with the owner acting (no actor), and at the account stage, after
    /// the row's writes, the session carried over to a new version ([`Sessions::CarryOver`],
    /// which `run` must have): a new pair living `lifetimes`, the restriction the account has
    /// after the writes, every other session ended. Returns that session's new pair with what
    /// the rest left.
    ///
    /// # Errors
    ///
    /// As [`Self::execute_in`]; [`FlowError::LifecycleMismatch`] also for a transition that
    /// carries no session over or ends in no live account, for writes that leave the account
    /// with another restriction than the decided state's (checked before the session takes it),
    /// or one that removes the account.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub(super) fn execute_session_in<'f, 't: 'f>(
        &'f self,
        mut held: HeldSession<'t>,
        sessions: &'f SessionStore,
        lifetimes: TokenLifetimes,
        transition: Transition<'f>,
        context: &'f H::Context,
        wake: &'f mut MailOutboxWake,
    ) -> impl Future<Output = Result<(IssuedSession, Executed<'t>), FlowError<H::Error>>> + 'f {
        // A plain `fn` around an `async move` block, as `finish_in`.
        async move {
            let State::Live(decided) = transition.state else {
                return Err(FlowError::LifecycleMismatch);
            };
            if transition.effects.sessions != Some(Sessions::CarryOver) {
                return Err(FlowError::LifecycleMismatch);
            }
            // The account stage in a block, as in `execute_in`.
            let (issued, rest) = {
                let former = held.held().account().email().to_owned();
                self.write_account_in(held.held_mut(), &transition.effects)
                    .await?;
                // After the row's writes: the session takes the account's restriction now, which
                // must be the decided state's (one rule, `Live::restriction`).
                let lock = held.held();
                if Live::of(lock.account(), lock.locked_at()).restriction() != decided.restriction()
                {
                    return Err(FlowError::LifecycleMismatch);
                }
                let issued = sessions.carry_over_in(&mut held, lifetimes).await?;
                let mut mfa: Held<'t, Mfa> = held.into_held().advance();
                if transition.effects.second_factors == FactorRemoval::Remove {
                    remove_second_factors_in(&self.second_factors, &mut mfa).await?;
                }
                let reached = self
                    .through_links_in(mfa, &transition.effects, transition.state)
                    .await?;
                let Reached::Identity(identity) = reached else {
                    return Err(FlowError::LifecycleMismatch);
                };
                (
                    issued,
                    self.finish_in(identity, None, former, transition, Some(context), wake),
                )
            };
            Ok((issued, rest.await?))
        }
    }

    /// The account stage of `effects`: the row's writes, and a deletion's sessions.
    pub(super) async fn write_account_in(
        &self,
        held: &mut Held<'_>,
        effects: &Effects<'_>,
    ) -> Result<(), FlowError<H::Error>> {
        if effects.sessions == Some(Sessions::Delete) {
            self.accounts.delete_sessions_in(held).await?;
        }
        for write in &effects.writes {
            if self.accounts.write_in(held, write).await? == AddressWrite::Taken {
                return Err(FlowError::AddressTakenMeanwhile);
            }
        }
        Ok(())
    }

    /// The last stages, at the account's last lock (`identity`, which
    /// [`Self::through_links_in`] reached): the product's hooks, the audits and their notices
    /// (`former` is the address before the event), the end; then the check of the state. Its own
    /// future, apart from the earlier stages', so their locks are not kept beside the audits'.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub(super) fn finish_in<'f, 't: 'f>(
        &'f self,
        identity: Held<'t, Identity>,
        actor: Option<AccountId>,
        former: String,
        run: Transition<'f>,
        context: Option<&'f H::Context>,
        wake: &'f mut MailOutboxWake,
    ) -> impl Future<Output = Result<Executed<'t>, FlowError<H::Error>>> + 'f {
        // A plain `fn` around an `async move` block: an `async fn` keeps each argument twice in
        // its future (as passed, and moved into a local), and this future nests in every flow's.
        async move {
            let effects = &run.effects;
            let expected = run.state;
            for hook in &effects.hooks {
                // Forge's credentials of the account first: its external identities, at this
                // stage's lock.
                #[cfg(feature = "external")]
                if *hook == Hook::RemoveCredentials {
                    crate::external::store::delete_account_identities_in(identity.auth()).await?;
                }
                self.hook_in(&identity, hook, context).await?;
            }
            if effects.purge == Purge::Queue {
                let purge = AccountPurge::<H>::task(identity.account().id());
                let txn = identity.auth().transaction();
                let _queued = self.tasks.enqueue_in(&txn, purge).await?;
            }
            let mut mailed = false;
            if !effects.audits.is_empty() {
                let context = context.ok_or(FlowError::LifecycleMismatch)?;
                let account = identity.account();
                // Each notice and audit under its own key, inline: the outbox's and the audit
                // log's writes are the largest futures here, and a layer around them would add
                // its own arguments to every flow's future.
                for audit in &effects.audits {
                    let key = fresh_key(audit.event.as_str())?;
                    if let Some(notice) = audit.notice {
                        let mail = match notice {
                            Notice::PasswordChanged => {
                                FlowMail::PasswordChanged(NoticeMail { account, key: &key })
                            }
                            #[cfg(feature = "mfa")]
                            Notice::SecondFactorRemoved => {
                                FlowMail::SecondFactorRemoved(NoticeMail { account, key: &key })
                            }
                            // Without second factors nothing is removed, so no notice is asked.
                            #[cfg(not(feature = "mfa"))]
                            Notice::SecondFactorRemoved => {
                                return Err(FlowError::LifecycleMismatch);
                            }
                            Notice::EmailChanged => FlowMail::EmailChanged(AddressNotice {
                                account,
                                to: &former,
                                key: &key,
                            }),
                        };
                        // The notices of changes are composed outside a delivery: no profile.
                        self.queue_mail_in(identity.auth(), &mail, None, context, &mut *wake)
                            .await?;
                        mailed = true;
                    }
                    let entry = FlowAudit {
                        event: audit.event,
                        account: AuditedAccount::Live(account),
                        actor,
                        mailing: None,
                        #[cfg(feature = "external")]
                        identity: None,
                        key: &key,
                    };
                    self.audit_in(identity.auth(), &entry, context).await?;
                }
            }
            match effects.end {
                End::MarkDeleted(name) => {
                    if expected != State::Deleted(name) {
                        return Err(FlowError::LifecycleMismatch);
                    }
                    Ok(Executed::Deleted(
                        self.accounts.mark_deleted_in(identity, name).await?,
                    ))
                }
                End::Keep | End::ReleaseHold => {
                    if expected != State::Live(Live::of(identity.account(), identity.locked_at())) {
                        return Err(FlowError::LifecycleMismatch);
                    }
                    if effects.end == End::ReleaseHold {
                        AccountStore::delete_hold_in(
                            identity.auth(),
                            identity.account().username(),
                        )
                        .await?;
                    }
                    Ok(Executed::Kept {
                        held: identity,
                        mailed,
                    })
                }
                End::Remove | End::ReleaseName => Err(FlowError::LifecycleMismatch),
            }
        }
    }

    /// Writes `run`'s effects for the account `held` locks at the stage it is held at, without
    /// moving it: the row's writes, the check of the state the decision named, the product's
    /// hooks, the audits (the owner acting). The rule: a flow whose stage order does not fit a
    /// full run applies its decision with this: the email change takes its allowance (a later
    /// stage) before the pending address, the silent proof holds the account at the identity
    /// stage already, and the provider's creation goes on to the provider's lock and the flow
    /// after it (a full run would pass them).
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; [`FlowError::AddressTakenMeanwhile`] as
    /// [`Self::write_account_in`]; [`FlowError::LifecycleMismatch`] before anything is written
    /// when an effect is bound to another stage (`Effects::stay_at_stage`), or after the writes
    /// when the account is not in the decided state.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub(super) fn execute_at<'f, 't: 'f, S: 'f>(
        &'f self,
        held: &'f mut Held<'t, S>,
        run: &'f Transition<'_>,
        context: &'f H::Context,
    ) -> impl Future<Output = Result<(), FlowError<H::Error>>> + 'f {
        // A plain `fn` around an `async move` block, as `finish_in`.
        async move {
            let effects = &run.effects;
            if !effects.stay_at_stage() {
                return Err(FlowError::LifecycleMismatch);
            }
            for write in &effects.writes {
                if self.accounts.write_in(held, write).await? == AddressWrite::Taken {
                    return Err(FlowError::AddressTakenMeanwhile);
                }
            }
            if run.state != State::Live(Live::of(held.account(), held.locked_at())) {
                return Err(FlowError::LifecycleMismatch);
            }
            for hook in &effects.hooks {
                self.hook_in(held, hook, Some(context)).await?;
            }
            let account = held.account();
            for audit in &effects.audits {
                let key = fresh_key(audit.event.as_str())?;
                let entry = FlowAudit {
                    event: audit.event,
                    account: AuditedAccount::Live(account),
                    actor: None,
                    mailing: None,
                    #[cfg(feature = "external")]
                    identity: None,
                    key: &key,
                };
                self.audit_in(held.auth(), &entry, context).await?;
            }
            Ok(())
        }
    }

    /// Runs the product's `hook` for the account `held` locks (`context`, the product's, for the
    /// hooks that take it): the product's rows only; Forge's part of a hook is the caller's
    /// ([`Self::finish_in`] removes the external identities of [`Hook::RemoveCredentials`]).
    async fn hook_in<S>(
        &self,
        held: &Held<'_, S>,
        hook: &Hook<'_>,
        #[cfg_attr(
            not(feature = "external"),
            expect(
                unused_variables,
                reason = "only the external provider's hook takes it"
            )
        )]
        context: Option<&H::Context>,
    ) -> Result<(), FlowError<H::Error>> {
        let (auth, account) = (held.auth(), held.account());
        match *hook {
            Hook::RemoveCredentials => {
                self.hooks
                    .remove_credentials_in(auth.transaction(), account)
                    .await
            }
            Hook::AccountDeleted => {
                self.hooks
                    .account_deleted_in(auth.transaction(), account)
                    .await
            }
            Hook::AccountRecovered(credentials) => {
                self.hooks
                    .account_recovered_in(auth.transaction(), account, credentials)
                    .await
            }
            #[cfg(feature = "external")]
            Hook::AccountCreated { display_name } => {
                let context = context.ok_or(FlowError::LifecycleMismatch)?;
                self.hooks
                    .account_created_in(auth.transaction(), account, display_name, context)
                    .await
            }
            // Without external providers nothing creates one, so no hook is asked.
            #[cfg(not(feature = "external"))]
            Hook::AccountCreated { .. } => return Err(FlowError::LifecycleMismatch),
        }
        .map_err(FlowError::Hook)
    }

    /// The stages after the second factors up to the links: the session version, the
    /// allowances, the spent link, the links, and an upkeep's removal. It never applies
    /// `second_factors` (the caller removed them, or they were a
    /// [`Need`](crate::accounts::lifecycle::Need)), nor the row's writes
    /// ([`Self::write_account_in`]).
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub(super) fn through_links_in<'f, 't: 'f>(
        &'f self,
        mfa: Held<'t, Mfa>,
        effects: &'f Effects<'_>,
        expected: State,
    ) -> impl Future<Output = Result<Reached<'t>, FlowError<H::Error>>> + 'f {
        async move {
            let mut mfa = mfa;
            #[cfg(feature = "legacy-recovery-codes")]
            if effects.legacy_recovery_codes
                == crate::accounts::lifecycle::LegacyRecoveryCodesRemoval::Delete
            {
                self.second_factors
                    .delete_legacy_recovery_codes_in(mfa.auth())
                    .await?;
            }
            if effects.sessions == Some(Sessions::Every) {
                self.accounts.bump_session_version(&mut mfa).await?;
            }
            let cooldown: Held<'t, Cooldown> = mfa.advance();
            match effects.allowances {
                Allowances::Keep => {}
                Allowances::Delete => {
                    self.cooldowns.delete_account_in(cooldown.auth()).await?;
                }
                Allowances::Clear(cleared) => {
                    let subject = VerificationSubject::account_of(cooldown.auth())?;
                    self.cooldowns
                        .clear_in(
                            cooldown.auth(),
                            verification(cleared),
                            &[CooldownSubject::Subject(&subject)],
                        )
                        .await?;
                }
            }
            let token: Held<'t, Token> = cooldown.advance();
            if let Some(MailedLink(found)) = effects.spend_link
                && self
                    .tokens
                    .consume_link_in(token.auth(), found.clone())
                    .await?
                    .is_none()
            {
                return Ok(Reached::LinkGone);
            }
            for links in &effects.links {
                self.end_links_in(token.auth(), *links).await?;
            }
            if effects.end != End::Remove {
                return Ok(Reached::Identity(token.advance()));
            }
            if expected != State::Absent {
                return Err(FlowError::LifecycleMismatch);
            }
            if !AccountStore::remove_unactivated_in(&token).await? {
                return Ok(Reached::Gone);
            }
            AccountStore::delete_hold_in(token.auth(), token.account().username()).await?;
            Ok(Reached::Removed)
        }
    }

    /// Writes `effects` where no account is held: a name no account has. Only its hold goes.
    ///
    /// # Errors
    ///
    /// The account store's error; [`FlowError::LifecycleMismatch`] for anything else.
    pub(super) async fn execute_unheld_in<S, A: crate::stage::Holder>(
        &self,
        auth: &AuthTxn<'_, S, A>,
        username: &str,
        run: &Transition<'_>,
    ) -> Result<(), FlowError<H::Error>> {
        let effects = &run.effects;
        if effects.end != End::ReleaseHold
            || !only(effects, &Effects::default())
            || run.state != State::Absent
        {
            return Err(FlowError::LifecycleMismatch);
        }
        AccountStore::delete_hold_in(auth, username).await?;
        Ok(())
    }

    /// Writes `run` for the deleted account `held` locks: its name's release, then the audits
    /// (which name it as released), and checks it is then in `run`'s state.
    ///
    /// # Errors
    ///
    /// A store's error; [`FlowError::LifecycleMismatch`] for a write a deleted account doesn't
    /// take, or a name the release left otherwise.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub(super) fn execute_deleted_in<'f>(
        &'f self,
        held: &'f mut DeletedAdminHeld<'_>,
        run: Transition<'f>,
        context: &'f H::Context,
    ) -> impl Future<Output = Result<(), FlowError<H::Error>>> + 'f {
        // A plain `fn` around an `async move` block, as `finish_in`.
        async move {
            let effects = &run.effects;
            if !matches!(effects.end, End::Keep | End::ReleaseName)
                || !only(
                    effects,
                    &Effects {
                        audits: effects.audits.clone(),
                        ..Effects::default()
                    },
                )
            {
                return Err(FlowError::LifecycleMismatch);
            }
            // The name first: the audit names the account as released.
            if effects.end == End::ReleaseName {
                self.accounts.release_name_in(held.deleted_mut()).await?;
            }
            let name = if held.target().name_released() {
                DeletedName::Released
            } else {
                DeletedName::Reserved
            };
            if run.state != State::Deleted(name) {
                return Err(FlowError::LifecycleMismatch);
            }
            for audit in &effects.audits {
                let key = fresh_key(audit.event.as_str())?;
                let entry = FlowAudit {
                    event: audit.event,
                    account: AuditedAccount::Deleted(held.target()),
                    actor: held.actor().account(),
                    mailing: None,
                    #[cfg(feature = "external")]
                    identity: None,
                    key: &key,
                };
                self.audit_in(held.auth(), &entry, context).await?;
            }
            Ok(())
        }
    }

    /// Writes the one audit of a refused creation (`AccountFlows::create_account_in`), which
    /// names the account it would have made ([`AuditedAccount::NotCreated`]), and nothing else.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; [`FlowError::LifecycleMismatch`] for a refusal that audits
    /// anything but the refused creation, once.
    pub(super) async fn audit_refused_creation_in(
        &self,
        auth: &AuthTxn<'_, Open, NoAccount>,
        new: &NewAccount<'_>,
        actor: AdminActor,
        refusal: &Refusal,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let [audit] = refusal.audits.as_slice() else {
            return Err(FlowError::LifecycleMismatch);
        };
        if audit.notice.is_some()
            || audit.event != AccountEvent::AdministrationRefused(AdminAction::Create)
        {
            return Err(FlowError::LifecycleMismatch);
        }
        let key = fresh_key(audit.event.as_str())?;
        let entry = FlowAudit {
            event: audit.event,
            account: AuditedAccount::NotCreated(new),
            actor: actor.account(),
            mailing: None,
            #[cfg(feature = "external")]
            identity: None,
            key: &key,
        };
        self.audit_in(auth, &entry, context).await
    }

    /// Ends `links` of the account `auth` holds.
    async fn end_links_in(
        &self,
        auth: &AuthTxn<'_, Token>,
        links: Links,
    ) -> Result<(), FlowError<H::Error>> {
        let ended = match links {
            Links::All => {
                self.tokens.delete_account_in(auth).await?;
                return Ok(());
            }
            Links::Of(ended) => verification(ended),
        };
        let subject = VerificationSubject::account_of(auth)?;
        self.tokens.revoke_in(auth, ended, &subject).await?;
        Ok(())
    }
}

/// The verification purpose of the lifecycle's `named`: its mail flow's.
fn verification(named: Purpose) -> &'static VerificationPurpose {
    purpose(match named {
        Purpose::PasswordReset => MailFlow::PasswordReset,
        Purpose::Activation => MailFlow::Activation,
        Purpose::EmailChange => MailFlow::EmailChange,
    })
}

/// Whether `effects` writes nothing beyond `allowed` (its fields set, or empty).
fn only(effects: &Effects<'_>, allowed: &Effects<'_>) -> bool {
    (effects.writes.is_empty() || !allowed.writes.is_empty())
        && (effects.sessions.is_none() || allowed.sessions.is_some())
        && (effects.second_factors == FactorRemoval::Keep
            || effects.second_factors == allowed.second_factors)
        && (effects.allowances == Allowances::Keep || effects.allowances == allowed.allowances)
        && (effects.spend_link.is_none() || allowed.spend_link.is_some())
        && (effects.links.is_empty() || !allowed.links.is_empty())
        && (effects.hooks.is_empty() || !allowed.hooks.is_empty())
        && (effects.audits.is_empty() || !allowed.audits.is_empty())
}
