//! The executor: the only code that writes what the lifecycle decided ([`Effects`], a
//! refusal's audits). It runs the effects stage by stage in the lock order, as [`Effects`] lays
//! them out, so no transition can write out of order.

use super::Inner;
use super::deliver::fresh_key;
use super::error::FlowError;
use super::hooks::{AccountHooks, AddressNotice, AuditedAccount, FlowAudit, FlowMail, NoticeMail};
use super::policy::{EMAIL_CHANGE, PASSWORD_RESET};
use crate::accounts::lifecycle::{Audit, Effects, End, Hook, Links, Notice, Sessions};
use crate::accounts::{AccountStore, AddressWrite, DeletedAccount, DeletedAdminHeld, Held};
use crate::stage::{Cooldown, Identity, Mfa, Token};
use crate::verification::VerificationSubject;
use crate::{AccountId, AuthTxn};

/// What executing a transition left.
#[derive(Debug)]
pub(super) enum Executed<'t> {
    /// The account stays, locked at the last stage.
    Kept {
        held: Held<'t, Identity>,
        /// Whether a notice went to the outbox: notify the outbox consumer after the commit.
        mailed: bool,
    },
    /// The account was marked deleted: what is left of it.
    Deleted(DeletedAccount),
    /// The account's row was deleted for good (`true`), or found gone (`false`, nothing written
    /// after the links).
    Removed(bool),
}

impl<H: AccountHooks> Inner<H> {
    /// Writes `effects` for the account `held` locks, `actor` acting (audited as such), stage by
    /// stage. `context` is the product's, for the audits and their notices; `None` where the
    /// flow has none (the upkeep's removal), which then audits nothing.
    ///
    /// # Errors
    ///
    /// A store's or a hook's error; [`FlowError::LifecycleMismatch`] for an audit without a
    /// context.
    pub(super) async fn execute_in<'t>(
        &self,
        mut held: Held<'t>,
        actor: Option<AccountId>,
        effects: &Effects<'_>,
        context: Option<&H::Context>,
    ) -> Result<Executed<'t>, FlowError<H::Error>> {
        let former = held.account().email().to_owned();
        self.write_account_in(&mut held, effects).await?;
        let mut mfa: Held<'t, Mfa> = held.advance();
        if effects.second_factors {
            self.remove_second_factors_in(&mut mfa).await?;
        }
        self.execute_rest_in(mfa, actor, &former, effects, context)
            .await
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

    /// What follows the second factors: the session version, the allowances, the links, the
    /// product's hooks, the audits and their notices (`former` is the address before the
    /// event), the end.
    pub(super) async fn execute_rest_in<'t>(
        &self,
        mut mfa: Held<'t, Mfa>,
        actor: Option<AccountId>,
        former: &str,
        effects: &Effects<'_>,
        context: Option<&H::Context>,
    ) -> Result<Executed<'t>, FlowError<H::Error>> {
        if effects.sessions == Some(Sessions::Every) {
            self.accounts.bump_session_version(&mut mfa).await?;
        }
        let cooldown: Held<'t, Cooldown> = mfa.advance();
        if effects.allowances {
            self.cooldowns.delete_account_in(cooldown.auth()).await?;
        }
        let token: Held<'t, Token> = cooldown.advance();
        for links in &effects.links {
            self.end_links_in(token.auth(), *links).await?;
        }
        if effects.end == End::Remove {
            if !AccountStore::remove_unactivated_in(&token).await? {
                return Ok(Executed::Removed(false));
            }
            AccountStore::delete_hold_in(token.auth(), token.account().username()).await?;
            return Ok(Executed::Removed(true));
        }
        let identity: Held<'t, Identity> = token.advance();
        for hook in &effects.hooks {
            let (auth, account) = (identity.auth(), identity.account());
            match hook {
                Hook::RemoveCredentials => self.hooks.remove_credentials_in(auth, account).await,
                Hook::AccountDeleted => self.hooks.account_deleted_in(auth, account).await,
            }
            .map_err(FlowError::Hook)?;
        }
        let mut mailed = false;
        if !effects.audits.is_empty() {
            let context = context.ok_or(FlowError::LifecycleMismatch)?;
            for audit in &effects.audits {
                mailed |= self
                    .audit_live_in(&identity, actor, former, *audit, context)
                    .await?;
            }
        }
        match effects.end {
            End::MarkDeleted { release_name } => Ok(Executed::Deleted(
                self.accounts
                    .mark_deleted_in(identity, release_name)
                    .await?,
            )),
            End::ReleaseHold => {
                AccountStore::delete_hold_in(identity.auth(), identity.account().username())
                    .await?;
                Ok(Executed::Kept {
                    held: identity,
                    mailed,
                })
            }
            End::ReleaseName => Err(FlowError::LifecycleMismatch),
            End::Keep | End::Remove => Ok(Executed::Kept {
                held: identity,
                mailed,
            }),
        }
    }

    /// Writes `effects` where no account is held: a name no account has. Only its hold goes.
    ///
    /// # Errors
    ///
    /// The account store's error; [`FlowError::LifecycleMismatch`] for anything else.
    pub(super) async fn execute_unheld_in<S, A>(
        &self,
        auth: &AuthTxn<'_, S, A>,
        username: &str,
        effects: &Effects<'_>,
    ) -> Result<(), FlowError<H::Error>> {
        if effects.end != End::ReleaseHold || !only(effects, &Effects::default()) {
            return Err(FlowError::LifecycleMismatch);
        }
        AccountStore::delete_hold_in(auth, username).await?;
        Ok(())
    }

    /// Writes `effects` for the deleted account `held` locks: the audits, then its name's
    /// release.
    ///
    /// # Errors
    ///
    /// A store's error; [`FlowError::LifecycleMismatch`] for a write a deleted account doesn't
    /// take.
    pub(super) async fn execute_deleted_in(
        &self,
        held: &mut DeletedAdminHeld<'_>,
        effects: &Effects<'_>,
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        let release = Effects {
            audits: effects.audits.clone(),
            end: effects.end,
            ..Effects::default()
        };
        if !only(effects, &release) || !matches!(effects.end, End::Keep | End::ReleaseName) {
            return Err(FlowError::LifecycleMismatch);
        }
        self.audit_deleted_in(held, &effects.audits, context)
            .await?;
        if effects.end == End::ReleaseName {
            self.accounts.release_name_in(held.deleted_mut()).await?;
        }
        Ok(())
    }

    /// Writes `audits` (a refusal's, or a release's) for the deleted account `held` locks.
    pub(super) async fn audit_deleted_in(
        &self,
        held: &DeletedAdminHeld<'_>,
        audits: &[Audit],
        context: &H::Context,
    ) -> Result<(), FlowError<H::Error>> {
        for audit in audits {
            let key = fresh_key(audit.event.as_str())?;
            self.audit_in(
                held.auth(),
                &FlowAudit {
                    event: audit.event,
                    account: AuditedAccount::Deleted(held.target()),
                    actor: held.actor(),
                    repeat: false,
                    key: &key,
                },
                context,
            )
            .await?;
        }
        Ok(())
    }

    /// Ends `links` of the account `auth` holds.
    async fn end_links_in(
        &self,
        auth: &AuthTxn<'_, Token>,
        links: Links,
    ) -> Result<(), FlowError<H::Error>> {
        let purpose = match links {
            Links::All => {
                self.tokens.delete_account_in(auth).await?;
                return Ok(());
            }
            Links::PasswordReset => &PASSWORD_RESET,
            Links::EmailChange => &EMAIL_CHANGE,
        };
        let subject = VerificationSubject::account_of(auth)?;
        self.tokens.revoke_in(auth, purpose, &subject).await?;
        Ok(())
    }

    /// Writes `audit` of the live account `held` locks, `actor` acting, with its notice under
    /// the same key: to the address as written, or for [`Notice::EmailChanged`] to `former`.
    /// Whether a notice went to the outbox.
    pub(super) async fn audit_live_in<S>(
        &self,
        held: &Held<'_, S>,
        actor: Option<AccountId>,
        former: &str,
        audit: Audit,
        context: &H::Context,
    ) -> Result<bool, FlowError<H::Error>> {
        let account = held.account();
        let key = fresh_key(audit.event.as_str())?;
        let mail = audit.notice.map(|notice| match notice {
            Notice::PasswordChanged => FlowMail::PasswordChanged(NoticeMail { account, key: &key }),
            Notice::SecondFactorRemoved => {
                FlowMail::SecondFactorRemoved(NoticeMail { account, key: &key })
            }
            Notice::EmailChanged => FlowMail::EmailChanged(AddressNotice {
                account,
                to: former,
                key: &key,
            }),
        });
        if let Some(mail) = &mail {
            self.queue_mail_in(held.auth(), mail, context).await?;
        }
        self.audit_in(
            held.auth(),
            &FlowAudit {
                event: audit.event,
                account: AuditedAccount::Live(account),
                actor,
                repeat: false,
                key: &key,
            },
            context,
        )
        .await?;
        Ok(mail.is_some())
    }
}

/// Whether `effects` writes nothing beyond `allowed` (its fields set, or empty).
fn only(effects: &Effects<'_>, allowed: &Effects<'_>) -> bool {
    (effects.writes.is_empty() || !allowed.writes.is_empty())
        && (effects.sessions.is_none() || allowed.sessions.is_some())
        && (!effects.second_factors || allowed.second_factors)
        && (!effects.allowances || allowed.allowances)
        && (effects.links.is_empty() || !allowed.links.is_empty())
        && (effects.hooks.is_empty() || !allowed.hooks.is_empty())
        && (effects.audits.is_empty() || !allowed.audits.is_empty())
}
