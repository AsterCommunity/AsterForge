//! Invitations (#683): an administrator invites an address, Forge mails the link, and accepting it
//! creates the account with the address proven, because only the mail to that address carried the
//! link (option A: there is no invitation URL besides the mail).
//! [`AccountFlows::issue_invitation_in`], [`AccountFlows::revoke_invitation_in`],
//! [`AccountFlows::find_invitation`] and [`AccountFlows::accept_invitation_in`]; the list is
//! [`AccountStore::invitation_page`](crate::accounts::AccountStore::invitation_page).
//!
//! Every decision is the invitation lifecycle's ([`invitation::next`]) or, for the account the
//! acceptance creates, the account lifecycle's ([`Event::AcceptInvitation`]). The product keeps
//! who may invite (its [`AccountHooks::may_administer_in`], [`AdminRequest::Invite`]) and who may
//! revoke (its route's guard: a revocation only takes access away), what the new account gets (its
//! profile row, written in the acceptance's transaction) and its address rules (checked before an
//! issue and before an acceptance).

use std::future::Future;

use aster_forge_mail::MailOutboxWake;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::url::{PublicOrigin, RequestOrigin};
use aster_forge_validation::email::NormalizedEmail;
use aster_forge_validation::identity::login::LoginIdentifier;
use aster_forge_validation::identity::username::Username;
use chrono::{DateTime, TimeDelta, Utc};

use super::AccountFlows;
use super::deliver::fresh_key;
use super::error::FlowError;
use super::execute::Executed;
use super::hooks::{
    AccountHooks, AdminRequest, AuditedAccount, FlowAudit, FlowMail, InvitationMail,
};
use super::policy::{INVITATION, PasswordSignIn};
use crate::accounts::AccountStoreError;
use crate::accounts::lifecycle::invitation::{
    self, AddressOwner, Decision, Effect, Ended, Need, Reason, Refusal, State,
};
use crate::accounts::lifecycle::{
    self, AccountEvent, AdminAction, Allowances, Effects, End, Event, FactorRemoval, Standing,
    Write,
};
use crate::accounts::{
    AdminActor, CreatedRow, Held, Invitation, InvitationId, LockedInvitation, NewRow, NewlyCreated,
    RowStanding,
};
use crate::credentials::NewPasswordHash;
use crate::sessions::{Actor, ActorLock, Recency};
use crate::stage::Holder;
use crate::stage::{Cooldown, Identity, Mfa, NoAccount, Open, Token};
use crate::verification::{
    Allowance, AllowanceCount, AllowanceDecision, AllowanceWindow, CooldownPeriod,
    CooldownStoreError, CooldownSubject, FoundLink, Lifetime, LinkSecret, TokenTtl,
    VerificationSubject,
};
use crate::{AccountId, AuthTxn};

/// The kind of an invitation link's subject: `com.astercosm.forge.auth.invitation#<id>`.
const SUBJECT_KIND: ReverseDns = ReverseDns::new("com.astercosm.forge.auth.invitation");

/// The invitation mails an address may receive: one a minute and five a day, whoever invites it,
/// so a mistaken or repeated invitation can't flood an address.
fn allowance() -> Result<Allowance, CooldownStoreError> {
    Allowance::new(&[
        AllowanceWindow::new(AllowanceCount::new::<1>(), CooldownPeriod::secs::<60>()),
        AllowanceWindow::new(AllowanceCount::new::<5>(), CooldownPeriod::secs::<86_400>()),
    ])
}

/// What [`AccountFlows::issue_invitation_in`] did.
#[derive(Debug)]
#[must_use]
pub enum InvitationIssue {
    /// The invitation, pending; its link is in the outbox. Any earlier pending invitation to the
    /// address was revoked with its link. The transaction's `MailOutboxWake` wakes the outbox's
    /// dispatcher after the commit.
    Issued(Invitation),
    /// A live account has the address: nothing was written but the address's allowance slot. It
    /// signs in, or resets its password.
    EmailTaken,
    /// The address received its invitation mails for now: nothing was written.
    AllowanceUsedUp {
        /// How long until another can go.
        retry_after: std::time::Duration,
    },
    /// The administrator's session ended: nothing was written.
    SignInAgain,
    /// The product's [`AccountHooks::may_administer_in`] refused it
    /// ([`AdminRequest::Invite`]): audited
    /// ([`AccountEvent::AdministrationRefused`] with [`AdminAction::Invite`]), nothing else
    /// written.
    Refused,
}

/// What [`AccountFlows::revoke_invitation_in`] did.
#[derive(Debug)]
#[must_use]
pub enum InvitationRevoke {
    /// Revoked: its link no longer works.
    Revoked(Invitation),
    /// Not pending (expired, accepted or revoked before): nothing was written. Its
    /// [`Invitation::state`] says which.
    NotPending(Invitation),
    /// No invitation has this id: nothing was written. End the transaction promptly.
    NotFound,
    /// The administrator's session ended: nothing was written.
    SignInAgain,
}

/// A pending invitation found by its link's token ([`AccountFlows::find_invitation`]), outside
/// any transaction: what the invitee's page shows before the form, and what
/// [`AccountFlows::accept_invitation_in`] takes. It authorizes nothing by itself: the acceptance
/// decides again under the invitation's lock. `Debug` hides the address.
pub struct FoundInvitation {
    link: FoundLink,
    id: InvitationId,
    email: NormalizedEmail,
    expires_at: DateTime<Utc>,
}

impl FoundInvitation {
    /// The invited address: the account's, fixed at the acceptance. Check it against the
    /// product's address rules before the form.
    #[must_use]
    pub fn email(&self) -> &str {
        self.email.as_str()
    }

    /// When the invitation ends.
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }
}

impl std::fmt::Debug for FoundInvitation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FoundInvitation")
            .field("id", &self.id)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// What [`AccountFlows::accept_invitation_in`] did.
#[derive(Debug)]
#[must_use]
pub enum InvitationAcceptance<'t> {
    /// The account, created and locked: active, its address proven, the invitation accepted and
    /// its link spent, the acceptance audited
    /// ([`AccountEvent::CreatedThroughInvitation`](crate::accounts::lifecycle::AccountEvent::CreatedThroughInvitation)).
    /// Write the product's profile row with its witness, in the same transaction.
    Accepted(NewlyCreated<'t, Identity>),
    /// An account, live or deleted, has the username, or a registration holds it: nothing was
    /// written; the invitation is still pending. Ask for another name.
    UsernameTaken,
    /// A live account has the invited address now: nothing was written. End the transaction
    /// promptly.
    EmailTaken,
}

impl<H: AccountHooks> AccountFlows<H> {
    /// Invites `email` in the product's transaction (`auth`, before any other statement but the
    /// product's own earlier locks), which the product commits; `by` acting
    /// ([`Actor::Offline`] for the server's command line). The invitation lives the policy's
    /// invitation lifetime (`FlowPolicy::with_invitation_lifetime`); its link is mailed
    /// ([`FlowMail::Invitation`], composed by the product) and goes nowhere else; any pending
    /// invitation to the address is revoked first, with its link. `wake` is the product
    /// transaction's [`MailOutboxWake`]: the invitation's create arms it, and the transaction's
    /// effects boundary wakes the dispatcher after the commit.
    ///
    /// Who may invite is the product's rule: its [`AccountHooks::may_administer_in`] decides
    /// ([`AdminRequest::Invite`]), as for [`Self::create_account_in`]. Its address rules are its
    /// route's.
    ///
    /// In order: `by` locked and its session judged under the lock
    /// ([`InvitationIssue::SignInAgain`]); the product's decision, under that lock
    /// ([`InvitationIssue::Refused`], audited, nothing else written: a refused actor spends no
    /// allowance slot of the address); the address's allowance (one a minute, five a day; its
    /// slots also make two issues to one address wait for each other:
    /// [`InvitationIssue::AllowanceUsedUp`], nothing written); who has the address (a plain read:
    /// [`InvitationIssue::EmailTaken`], which keeps the allowance slot it took: an issue to an
    /// address with an account still counts against it); the address's pending invitations, each
    /// locked by its key and revoked as the invitation lifecycle decides; the new row, its link
    /// and the mail.
    ///
    /// # Errors
    ///
    /// [`FlowError::Disabled`] while password sign-in is off (an invitee sets a password), before
    /// anything is read; [`FlowError::NoPublicOrigin`] while no public origin is configured (the
    /// link points at the one `request` names, else the first), before anything is read; a
    /// store's, the hook's or the outbox's error. Return it, so the transaction rolls back.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub fn issue_invitation_in<'f, 't: 'f>(
        &'f self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &'f Actor<'f>,
        email: &'f NormalizedEmail,
        request: &'f RequestOrigin,
        context: &'f H::Context,
        wake: &'f mut MailOutboxWake,
    ) -> impl Future<Output = Result<InvitationIssue, FlowError<H::Error>>> + Send + 'f {
        async move {
            let inner = &self.inner;
            let policy = inner.policy();
            if policy.password_sign_in() == PasswordSignIn::Disabled {
                return Err(FlowError::Disabled);
            }
            let origin = policy.link_origin(request)?;
            let actor = match inner
                .accounts
                .lock_actor_in(&auth, by, Recency::Any)
                .await?
            {
                ActorLock::Locked(actor) => actor,
                ActorLock::SignInAgain => return Ok(InvitationIssue::SignInAgain),
            };
            // The invitation lifecycle asks for each fact in turn: the product's decision under
            // the actor's lock, then, after the allowance, who has the address.
            let mut event = invitation::Event::Issue {
                allowed: None,
                address: None,
            };
            let Decision::Need(Need::MayInvite(ask)) = invitation::next(State::Absent, &mut event)
            else {
                return Err(FlowError::LifecycleMismatch);
            };
            ask.answer(
                inner
                    .hooks
                    .may_administer_in(auth.transaction(), actor, AdminRequest::Invite { email })
                    .await
                    .map_err(FlowError::Hook)?,
            );
            let ask = match invitation::next(State::Absent, &mut event) {
                Decision::Need(Need::AddressOwner(ask)) => ask,
                Decision::Refused(refusal) if refusal.reason == Reason::ProductRefused => {
                    self.audit_refused_issue_in(&auth, email, actor, &refusal, context)
                        .await?;
                    return Ok(InvitationIssue::Refused);
                }
                Decision::Next(_) | Decision::Refused(_) | Decision::Need(_) => {
                    return Err(FlowError::LifecycleMismatch);
                }
            };
            let issued_by = actor.account();
            // The allowance next: its slots are locked rows, and they make two issues to one
            // address wait for each other. It lets one a minute, judged by a clock read after the
            // slot's lock, so an issue that waited for another's slot finds it taken, unless that
            // transaction held it for over a minute.
            let cooldown: AuthTxn<'t, Cooldown, NoAccount> = auth.advance();
            if let AllowanceDecision::UsedUp { retry_after } = inner
                .cooldowns
                .try_take_in(
                    &cooldown,
                    &INVITATION,
                    &[CooldownSubject::Address(email)],
                    &allowance()?,
                )
                .await?
            {
                return Ok(InvitationIssue::AllowanceUsedUp { retry_after });
            }
            ask.answer(
                match inner
                    .accounts
                    .find_any_login_in(
                        &cooldown.transaction(),
                        &LoginIdentifier::Email(email.clone()),
                    )
                    .await?
                {
                    Some(_) => AddressOwner::LiveAccount,
                    None => AddressOwner::Nobody,
                },
            );
            let issue = match invitation::next(State::Absent, &mut event) {
                Decision::Next(issue) => issue,
                Decision::Refused(refusal) if refusal.reason == Reason::EmailTaken => {
                    return Ok(InvitationIssue::EmailTaken);
                }
                Decision::Refused(_) | Decision::Need(_) => {
                    return Err(FlowError::LifecycleMismatch);
                }
            };
            let token: AuthTxn<'t, Token, NoAccount> = cooldown.advance();
            self.supersede_pending_in(&token, email).await?;
            let new = Target::New {
                email,
                issued_by,
                ttl: policy.invitation_lifetime(),
                origin: &origin,
            };
            Ok(InvitationIssue::Issued(
                self.apply_in(&token, new, &issue, Some(context), Some(wake))
                    .await?,
            ))
        }
    }

    /// Revokes every pending invitation to `email`, each locked by its key and judged by the
    /// invitation lifecycle (`Supersede`), with its link: before a new one is inserted.
    async fn supersede_pending_in(
        &self,
        token: &AuthTxn<'_, Token, NoAccount>,
        email: &NormalizedEmail,
    ) -> Result<(), FlowError<H::Error>> {
        let pending = self
            .inner
            .accounts
            .pending_invitation_ids(&token.transaction(), email)
            .await?;
        for id in pending {
            // Gone meanwhile, or ended since the read: nothing to supersede.
            let Some(locked) = self
                .inner
                .accounts
                .lock_invitation_in(&token.transaction(), id)
                .await?
            else {
                continue;
            };
            // An expired one stays as it is: its link is dead already.
            if let Decision::Next(superseded) =
                invitation::next(locked.invitation.state(), &mut invitation::Event::Supersede)
            {
                self.apply_in(
                    token,
                    Target::Locked {
                        locked,
                        accepted: None,
                    },
                    &superseded,
                    None,
                    None,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Writes the audit of the product's refusal to invite `email`, the refusal's one
    /// ([`AccountEvent::AdministrationRefused`] with [`AdminAction::Invite`], naming the address:
    /// [`AuditedAccount::NotInvited`]), and nothing else.
    async fn audit_refused_issue_in(
        &self,
        auth: &AuthTxn<'_, Open, NoAccount>,
        email: &NormalizedEmail,
        actor: AdminActor,
        refusal: &Refusal,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let [audit] = refusal.audits.as_slice() else {
            return Err(FlowError::LifecycleMismatch);
        };
        if audit.notice.is_some()
            || audit.event != AccountEvent::AdministrationRefused(AdminAction::Invite)
        {
            return Err(FlowError::LifecycleMismatch);
        }
        let key = fresh_key(audit.event.as_str())?;
        let audit = FlowAudit {
            event: audit.event,
            account: AuditedAccount::NotInvited(email),
            actor: actor.account(),
            mailing: None,
            #[cfg(feature = "external")]
            identity: None,
            key: &key,
        };
        self.inner.audit_in(auth, &audit, context).await
    }

    /// Revokes the invitation `id` in the product's transaction (`auth`, as for
    /// [`Self::issue_invitation_in`]), `by` acting: its row is ended and its link revoked, as the
    /// invitation lifecycle decides under the row's lock. Who may revoke is the product's rule,
    /// checked by its route before.
    ///
    /// # Errors
    ///
    /// A store's error; return it, so the transaction rolls back.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub fn revoke_invitation_in<'f, 't: 'f>(
        &'f self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &'f Actor<'f>,
        id: InvitationId,
    ) -> impl Future<Output = Result<InvitationRevoke, FlowError<H::Error>>> + Send + 'f {
        async move {
            let inner = &self.inner;
            if let ActorLock::SignInAgain = inner
                .accounts
                .lock_actor_in(&auth, by, Recency::Any)
                .await?
            {
                return Ok(InvitationRevoke::SignInAgain);
            }
            let token: AuthTxn<'t, Token, NoAccount> = auth.advance();
            let Some(locked) = inner
                .accounts
                .lock_invitation_in(&token.transaction(), id)
                .await?
            else {
                return Ok(InvitationRevoke::NotFound);
            };
            match invitation::next(locked.invitation.state(), &mut invitation::Event::Revoke) {
                Decision::Next(revoke) => Ok(InvitationRevoke::Revoked(
                    self.apply_in(
                        &token,
                        Target::Locked {
                            locked,
                            accepted: None,
                        },
                        &revoke,
                        None,
                        None,
                    )
                    .await?,
                )),
                Decision::Refused(_) | Decision::Need(_) => {
                    Ok(InvitationRevoke::NotPending(locked.invitation))
                }
            }
        }
    }

    /// The pending invitation whose link's token is `token` (the secret of the mailed link, as
    /// the invitee's page brought it back), by plain reads outside any transaction: what the page
    /// shows before the form, and what [`Self::accept_invitation_in`] takes. `None` for a token
    /// the acceptance would refuse: malformed, unknown, expired, accepted or revoked, one answer
    /// for all (the link dies with its invitation).
    ///
    /// # Errors
    ///
    /// A store's error.
    pub async fn find_invitation(
        &self,
        token: &str,
    ) -> Result<Option<FoundInvitation>, FlowError<H::Error>> {
        let Some(secret) = LinkSecret::parse(token) else {
            return Ok(None);
        };
        let inner = &self.inner;
        let Some(link) = inner.tokens.find_link(&INVITATION, &secret).await? else {
            return Ok(None);
        };
        let Some(id) = id_of(link.subject()) else {
            return Ok(None);
        };
        let Some(read) = inner.accounts.find_invitation(inner.db(), id).await? else {
            return Ok(None);
        };
        let Decision::Next(_) = invitation::next(read.state(), &mut invitation::Event::Accept)
        else {
            return Ok(None);
        };
        // A pending invitation always keeps a normalized address: anything else is a row the
        // store never wrote.
        let Some(email) = read
            .email()
            .and_then(|email| NormalizedEmail::parse(email).ok())
        else {
            return Err(FlowError::Accounts(AccountStoreError::CorruptInvitation {
                invitation: id,
                column: "email",
            }));
        };
        Ok(Some(FoundInvitation {
            link,
            id,
            email,
            expires_at: read.expires_at(),
        }))
    }

    /// Accepts the invitation `found` ([`Self::find_invitation`]): creates the account
    /// `username`, with the invited address and `password` (hashed beforehand with the product's
    /// verifier, `CredentialVerifier::hash_new_password`), in the product's transaction (`auth`,
    /// before any other statement but the product's own earlier locks), which the product
    /// commits. The account starts active with its address proven: the invitee opened a link only
    /// the mail to that address carried. Allowed whether or not the product's open registration
    /// is on: that is what an invitation is for.
    ///
    /// The account lifecycle's [`Event::AcceptInvitation`] decides the account: its name is
    /// claimed and the row inserted, as every creation does, then its address proven. Then, under
    /// the invitation's lock, the invitation lifecycle accepts it and its link is consumed; last
    /// the acceptance is audited. Write the product's profile row with the returned witness.
    ///
    /// # Errors
    ///
    /// [`FlowError::Disabled`] while password sign-in is off, before anything;
    /// [`FlowError::InvitationEndedMeanwhile`] when the invitation was revoked, accepted or
    /// expired since it was found (the account was created by then); a store's or a hook's
    /// error. Return every error, so the transaction rolls back.
    #[expect(
        clippy::manual_async_fn,
        reason = "an `async fn` keeps each argument twice in its future; measured in tests/flows/stack.rs"
    )]
    pub fn accept_invitation_in<'f, 't: 'f>(
        &'f self,
        auth: AuthTxn<'t, Open, NoAccount>,
        found: FoundInvitation,
        username: &'f Username,
        password: &'f NewPasswordHash,
        context: &'f H::Context,
    ) -> impl Future<Output = Result<InvitationAcceptance<'t>, FlowError<H::Error>>> + Send + 'f
    {
        async move {
            let inner = &self.inner;
            if inner.policy().password_sign_in() == PasswordSignIn::Disabled {
                return Err(FlowError::Disabled);
            }
            let FoundInvitation {
                link,
                id,
                email,
                expires_at: _,
            } = found;
            // Acceptance queues no mail; the executor's wake is never armed here.
            let mut wake = MailOutboxWake::new(inner.mail_wakeup.clone());
            // Decided, inserted and taken to the last stage in a block that yields the
            // executor's future: the decision, the insert and the locks are gone from this
            // future before its await.
            let rest = {
                let mut event = Event::AcceptInvitation;
                let lifecycle::Decision::Next(mut transition) =
                    lifecycle::next(lifecycle::State::Absent, &mut event)
                else {
                    return Err(FlowError::LifecycleMismatch);
                };
                if !only_account_stage(&transition.effects) {
                    return Err(FlowError::LifecycleMismatch);
                }
                // The first write is the insert, which gives the lock the rest is written under.
                let Some(Write::Create {
                    standing: Standing::Assumed,
                    must_change_password,
                    status,
                }) = transition.effects.writes.first().copied()
                else {
                    return Err(FlowError::LifecycleMismatch);
                };
                transition.effects.writes.remove(0);
                let row = NewRow {
                    username,
                    email: &email,
                    password: Some(password.hash()),
                    standing: RowStanding::Assumed,
                    must_change_password,
                    status,
                };
                let mut held = match inner.accounts.create_row(auth, row).await? {
                    CreatedRow::Held(created) => created.into_held(),
                    CreatedRow::UsernameTaken(_) => {
                        return Ok(InvitationAcceptance::UsernameTaken);
                    }
                    CreatedRow::EmailTaken { .. } => return Ok(InvitationAcceptance::EmailTaken),
                };
                inner
                    .write_account_in(&mut held, &transition.effects)
                    .await?;
                transition.effects.writes.clear();
                let token = self
                    .accept_written_in(held.advance::<Mfa>(), id, link)
                    .await?;
                let former = email.as_str().to_owned();
                inner.finish_in(
                    token.advance(),
                    None,
                    former,
                    transition,
                    Some(context),
                    &mut wake,
                )
            };
            match rest.await? {
                Executed::Kept {
                    held,
                    mailed: false,
                } => Ok(InvitationAcceptance::Accepted(NewlyCreated::new(held))),
                Executed::Kept { mailed: true, .. }
                | Executed::Deleted(_)
                | Executed::Removed
                | Executed::Gone
                | Executed::LinkGone => Err(FlowError::LifecycleMismatch),
            }
        }
    }

    /// The invitation's part of an acceptance, for the account `mfa` holds (created, its address
    /// proven): through to the token stage, the invitation `id` locked and accepted as the
    /// invitation lifecycle decides, its link `link` consumed.
    async fn accept_written_in<'t>(
        &self,
        mfa: Held<'t, Mfa>,
        id: InvitationId,
        link: FoundLink,
    ) -> Result<Held<'t, Token>, FlowError<H::Error>> {
        let inner = &self.inner;
        let account = mfa.account().id();
        let token: Held<'t, Token> = mfa.advance::<Cooldown>().advance();
        let Some(locked) = inner
            .accounts
            .lock_invitation_in(&token.auth().transaction(), id)
            .await?
        else {
            return Err(FlowError::InvitationEndedMeanwhile);
        };
        let Decision::Next(accept) =
            invitation::next(locked.invitation.state(), &mut invitation::Event::Accept)
        else {
            return Err(FlowError::InvitationEndedMeanwhile);
        };
        let target = Target::Locked {
            locked,
            accepted: Some((account, link)),
        };
        self.apply_in(token.auth(), target, &accept, None, None)
            .await?;
        Ok(token)
    }

    /// The invitation's link, mailed to `email` for `ttl` (never past the invitation's end).
    #[expect(
        clippy::too_many_arguments,
        reason = "the invitation's link carries the transaction, invitation, email, ttl, origin, context and the transaction's wake"
    )]
    async fn mail_link_in<S: Holder>(
        &self,
        token: &AuthTxn<'_, Token, S>,
        invitation: &Invitation,
        email: &NormalizedEmail,
        ttl: TokenTtl,
        origin: &PublicOrigin,
        context: &H::Context,
        wake: &mut MailOutboxWake,
    ) -> Result<(), FlowError<H::Error>> {
        let inner = &self.inner;
        let plan = inner
            .tokens
            .plan_link_in(token, &INVITATION, &subject_of(invitation.id())?, None)
            .await?;
        let lifetime = Lifetime::new(ttl).not_after(invitation.expires_at());
        let link = inner.tokens.mail_link_in(token, plan, lifetime).await?;
        let key = fresh_key("invitation")?;
        let mail = FlowMail::Invitation(InvitationMail {
            to: email.as_str(),
            origin,
            link: link.secret(),
            expires_at: link.expires_at(),
            key: &key,
        });
        // No account yet: the invitation's mail composes with no profile.
        inner.queue_mail_in(token, &mail, None, context, wake).await
    }

    /// Applies `transition` to `target`, its effects in order: the one executor of the invitation
    /// lifecycle. `Insert` and `MailLink` act on a new invitation (its link mailed with
    /// `context`'s mail), `End`, `RevokeLink` and `ConsumeLink` on a locked one (accepted by the
    /// account and with the link `target` carries); any other pairing, or a state the writes did
    /// not reach, is [`FlowError::LifecycleMismatch`]. Returns the invitation as written.
    async fn apply_in<S: Holder>(
        &self,
        token: &AuthTxn<'_, Token, S>,
        target: Target<'_>,
        transition: &invitation::Transition,
        context: Option<&H::Context>,
        mut wake: Option<&mut MailOutboxWake>,
    ) -> Result<Invitation, FlowError<H::Error>> {
        let inner = &self.inner;
        let (mut written, mut target) = (None, target);
        for effect in &transition.effects {
            target = match (effect, target) {
                (
                    Effect::Insert,
                    Target::New {
                        email,
                        issued_by,
                        ttl,
                        origin,
                    },
                ) => {
                    let inserted = inner
                        .accounts
                        .insert_invitation_in(
                            &token.transaction(),
                            email,
                            issued_by,
                            TimeDelta::seconds(ttl.get::<i64>()),
                        )
                        .await?;
                    written = Some(inserted.invitation);
                    Target::New {
                        email,
                        issued_by,
                        ttl,
                        origin,
                    }
                }
                (
                    Effect::MailLink,
                    Target::New {
                        email,
                        issued_by,
                        ttl,
                        origin,
                    },
                ) => {
                    let (Some(invitation), Some(context)) = (&written, context) else {
                        return Err(FlowError::LifecycleMismatch);
                    };
                    let wake = wake.as_deref_mut().ok_or(FlowError::LifecycleMismatch)?;
                    // Boxed: the mail's future is the executor's largest part, and an acceptance or
                    // a revocation, which never mails, would otherwise carry it on the stack of
                    // the product's handler (the budgets in `tests/flows/invitations.rs`).
                    Box::pin(
                        self.mail_link_in(token, invitation, email, ttl, origin, context, wake),
                    )
                    .await?;
                    Target::New {
                        email,
                        issued_by,
                        ttl,
                        origin,
                    }
                }
                (Effect::End, Target::Locked { locked, accepted }) => {
                    let id = locked.invitation.id();
                    let ended = inner
                        .accounts
                        .end_invitation_in(
                            &token.transaction(),
                            locked,
                            ended(transition.state)?,
                            accepted.as_ref().map(|(account, _)| *account),
                        )
                        .await?;
                    written = Some(ended);
                    Target::Ended { id, accepted }
                }
                (Effect::RevokeLink, Target::Ended { id, accepted: None }) => {
                    inner
                        .tokens
                        .revoke_in(token, &INVITATION, &subject_of(id)?)
                        .await?;
                    Target::Done
                }
                (
                    Effect::ConsumeLink,
                    Target::Ended {
                        accepted: Some((_, link)),
                        ..
                    },
                ) => {
                    if inner.tokens.consume_link_in(token, link).await?.is_none() {
                        return Err(FlowError::InvitationEndedMeanwhile);
                    }
                    Target::Done
                }
                _ => return Err(FlowError::LifecycleMismatch),
            };
        }
        match written {
            Some(invitation) if invitation.state() == transition.state => Ok(invitation),
            _ => Err(FlowError::LifecycleMismatch),
        }
    }
}

/// What [`AccountFlows::apply_in`] applies the invitation lifecycle's effects to, as they move it
/// along.
enum Target<'a> {
    /// A new invitation of `email`: inserted, then its link mailed.
    New {
        email: &'a NormalizedEmail,
        issued_by: Option<AccountId>,
        ttl: TokenTtl,
        /// The public origin its link points at, fixed at the request.
        origin: &'a PublicOrigin,
    },
    /// A locked invitation, accepted by an account with the link found for it, or revoked.
    Locked {
        locked: LockedInvitation,
        accepted: Option<(AccountId, FoundLink)>,
    },
    /// Its row ended: its link next.
    Ended {
        id: InvitationId,
        accepted: Option<(AccountId, FoundLink)>,
    },
    /// Every effect applied.
    Done,
}

/// Whether an acceptance's effects stay at the account stage and the last one: the writes (the
/// insert, the proof) and the audit. The stages between, which the acceptance walks itself for
/// the invitation's lock, write nothing of the account.
fn only_account_stage(effects: &Effects<'_>) -> bool {
    effects.sessions.is_none()
        && effects.second_factors == FactorRemoval::Keep
        && effects.allowances == Allowances::Keep
        && effects.links.is_empty()
        && effects.hooks.is_empty()
        && effects.end == End::Keep
}

/// How the row of an invitation the lifecycle ended to `state` records it.
const fn ended<E>(state: State) -> Result<Ended, FlowError<E>> {
    match state {
        State::Accepted => Ok(Ended::Accepted),
        State::Revoked => Ok(Ended::Revoked),
        State::Absent | State::Pending | State::Expired => Err(FlowError::LifecycleMismatch),
    }
}

/// The link subject of the invitation `id`.
fn subject_of<E>(id: InvitationId) -> Result<VerificationSubject, FlowError<E>> {
    Ok(VerificationSubject::product_flow(&SUBJECT_KIND, id.get())?)
}

/// The invitation a link's subject names; `None` for any other subject.
fn id_of(subject: &VerificationSubject) -> Option<InvitationId> {
    subject
        .as_str()
        .strip_prefix(SUBJECT_KIND.as_str())?
        .strip_prefix('#')?
        .parse()
        .ok()
        .map(InvitationId::new)
}
