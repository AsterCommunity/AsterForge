//! Links: planning and mailing one (the live link again, or a new one), finding one by its
//! secret and consuming it.

use aster_forge_db::clock::{TxnClock, WaitBound};
use aster_forge_db::lock::LockedOne;
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

use super::super::error::{Result, VerificationStoreError};
use super::super::policy::Lifetime;
use super::super::secret::{IssueId, LinkKey, LinkSecret};
use super::super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};
use super::{
    FoundLink, Issue, IssuedLink, LINK, LinkPlan, Mailing, VerificationRecord,
    VerificationTokenStore, check_holder, database, ensure_locked, expiry, key, live,
    lock_existing, log_consumed, record, token, update_locked, write_issue,
};
use crate::AuthTxn;
use crate::stage::{Holder, Token};

impl VerificationTokenStore {
    /// Whether [`Self::mail_link_in`] would mail the live link of `purpose`, `subject` and
    /// `target` again rather than issue a new one, judged on the row as read now, for the
    /// product's mail allowance, which counts a link mailed again apart from a new one
    /// ([`LinkPlan::mailing`]). The rule is [`Self::mail_link_in`]'s, which judges again on
    /// the locked row and decides.
    ///
    /// Call it before the allowance. Its lock stage is free (it locks nothing), only the order
    /// matters. In the transaction holding the account (for an account subject) the read is
    /// current, since every writer of the account's tokens holds the account; for a flow subject
    /// another request may write the row before the mail locks it. Its clock reading takes no
    /// lock.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`](crate::verification::VerificationStoreError::AccountNotHeld)
    /// for an account subject the transaction does not hold;
    /// [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and
    /// [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database).
    pub(crate) async fn plan_link_in<S, H: Holder>(
        &self,
        txn: &AuthTxn<'_, S, H>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        target: Option<&VerificationTarget>,
    ) -> Result<LinkPlan> {
        check_holder(txn, subject)?;
        let row = token::Entity::find()
            .filter(key(subject, purpose))
            .one(&txn.transaction())
            .await
            .map_err(database)?;
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(VerificationStoreError::Clock)?;
        let mailing = if row.is_some_and(|row| {
            Self::mails_again(&self.link_key, &row, purpose, subject, target, now)
        }) {
            Mailing::Again
        } else {
            Mailing::New
        };
        Ok(LinkPlan {
            purpose: purpose.clone(),
            subject: subject.clone(),
            target: target.cloned(),
            mailing,
        })
    }

    /// The live link of `purpose` and `subject`, as read now without a lock: its target, with
    /// the binding its issue carried, or `None` when no live link is stored. For a flow's own
    /// re-issue decisions, which must judge the row the way [`Self::mail_link_in`] will: in the
    /// transaction holding the account (for an account subject) the read is current, since
    /// every writer of the account's tokens holds the account. Its lock stage is free (it locks
    /// nothing), only the order matters, and its clock reading takes no lock.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`](crate::verification::VerificationStoreError::AccountNotHeld)
    /// for an account subject the transaction does not hold;
    /// [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and
    /// [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database).
    pub(crate) async fn live_link_in<S, H: Holder>(
        &self,
        txn: &AuthTxn<'_, S, H>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
    ) -> Result<Option<VerificationTarget>> {
        check_holder(txn, subject)?;
        let row = token::Entity::find()
            .filter(key(subject, purpose))
            .one(&txn.transaction())
            .await
            .map_err(database)?;
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(VerificationStoreError::Clock)?;
        Ok(row
            .filter(|row| row.kind == LINK && live(row, now))
            .and_then(|row| VerificationTarget::stored(row.target, row.binding)))
    }

    /// Mails a link for `plan`'s purpose, subject and target, judged on the row under its lock
    /// with the clock read after the lock, whatever the plan read before. The live link is mailed
    /// again when it
    ///
    /// - is live, with more than half of its lifetime (issue to expiry) left;
    /// - has the same target and binding, compared exactly: a change of either always issues a
    ///   new link;
    /// - derives from the store's link key: after a key change
    ///   it no longer does.
    ///
    /// A repeat keeps the secret and the issue, and its expiry only ever moves earlier: to
    /// `min(stored expiry, now + lifetime, lifetime's not_after)`, written under the lock, so a
    /// shorter lifetime or an earlier cap (a flow ending sooner, the limit after a password
    /// change) binds the link already out, and a longer one never extends it. Otherwise a new
    /// link supersedes any token there; it expires at `min(now + lifetime, lifetime's
    /// not_after)` (microseconds, [`Lifetime::not_after`] truncated to them). [`IssuedLink::mailing`] tells
    /// which it was. So a request never ends a link another request just mailed, whoever planned
    /// what.
    ///
    /// The plan and the mail differ only when the row changed between them (another
    /// transaction wrote it, possible only without the account lock) or the link crossed half
    /// its lifetime in between. A planned new link that is mailed again spends a new-link slot of
    /// the allowance on a repeat; a planned repeat that becomes a new link is a link counted as a
    /// repeat. Every mail is counted once either way, so the links issued and mailed stay within
    /// the new-link and repeat limits together.
    ///
    /// Mail the secret only after the transaction call returned `Ok` (committed). Give each mail
    /// an idempotency key of its own, not the [`IssueId`]: a link mailed again has the same one.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`](crate::verification::VerificationStoreError::AccountNotHeld)
    /// for an account subject the transaction does not hold;
    /// [`VerificationStoreError::InvalidEntry`](crate::verification::VerificationStoreError::InvalidEntry)
    /// when the lifetime's cap is not after `now` (field
    /// [`VerificationField::NotAfter`](crate::verification::VerificationField::NotAfter));
    /// [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and
    /// [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database).
    /// Return the error from the callback so the transaction rolls back; a timeout around this
    /// call too (see the type's docs), or the commit could keep a dead placeholder row.
    /// Codes are written the same way (`reissue_code_in`).
    pub(crate) fn mail_link_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        plan: LinkPlan,
        lifetime: Lifetime,
    ) -> impl Future<Output = Result<IssuedLink>> {
        Self::mail_link_row(txn, &self.link_key, &self.clock, plan, lifetime)
    }

    /// [`Self::mail_link_in`] with the store's clock as a [`TxnClock`]: it reads only after the
    /// row's lock, with its witness (#852).
    pub(super) async fn mail_link_row<H: Holder>(
        txn: &AuthTxn<'_, Token, H>,
        link_key: &LinkKey,
        clock: &TxnClock,
        plan: LinkPlan,
        lifetime: Lifetime,
    ) -> Result<IssuedLink> {
        let LinkPlan {
            purpose,
            subject,
            target,
            mailing: _,
        } = plan;
        let (purpose, subject, target) = (&purpose, &subject, target.as_ref());
        check_holder(txn, subject)?;
        let db = &txn.transaction();
        aster_forge_db::pause_point!("verification_tokens.mail");
        let ensured = ensure_locked(db, purpose, subject).await?;
        let now = clock.now(&ensured).map_err(VerificationStoreError::Clock)?;
        if Self::mails_again(link_key, &ensured, purpose, subject, target, now) {
            aster_forge_logging::debug!(
                purpose = purpose.as_str(),
                "verification link mailed again"
            );
            let issue_id = IssueId::stored(ensured.issue_id.clone());
            let expires_at = shorten_expiry(db, purpose, subject, &ensured, now, lifetime).await?;
            return Ok(IssuedLink {
                secret: LinkSecret::derive(link_key, purpose, subject, &issue_id),
                expires_at,
                mailing: Mailing::Again,
            });
        }
        let issue_id = IssueId::generate();
        let secret = LinkSecret::derive(link_key, purpose, subject, &issue_id);
        let issue = Issue {
            purpose,
            subject,
            kind: LINK,
            target,
            attempts: 1,
            lifetime,
        };
        let expires_at = write_issue(db, issue, now, secret.hash(), &issue_id).await?;
        Ok(IssuedLink {
            secret,
            expires_at,
            mailing: Mailing::New,
        })
    }

    /// Whether `row` holds a link to mail again at `now`: a live link of `target` whose secret
    /// this store derives, with more than half of its lifetime left.
    fn mails_again(
        link_key: &LinkKey,
        row: &token::Model,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        target: Option<&VerificationTarget>,
        now: DateTime<Utc>,
    ) -> bool {
        let same_target = row.target.as_deref() == target.map(VerificationTarget::value)
            && row.binding.as_deref() == target.and_then(VerificationTarget::binding);
        let lifetime = row.expires_at.signed_duration_since(row.issued_at);
        let more_than_half_left =
            row.expires_at.signed_duration_since(now) > lifetime.checked_div(2).unwrap_or(lifetime);
        let issue_id = IssueId::stored(row.issue_id.clone());
        row.kind == LINK
            && live(row, now)
            && more_than_half_left
            && same_target
            && aster_forge_crypto::constant_time_eq(
                LinkSecret::derive(link_key, purpose, subject, &issue_id)
                    .hash()
                    .as_bytes(),
                row.token_hash.as_bytes(),
            )
    }

    /// The live link of `purpose` whose secret is `secret`, read without a lock and outside any
    /// transaction, so the product learns whom it is for (its subject) and can lock that account
    /// first. `None` for an unknown, expired, used or superseded link, or one of another purpose.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database).
    pub(crate) async fn find_link(
        &self,
        purpose: &VerificationPurpose,
        secret: &LinkSecret,
    ) -> Result<Option<FoundLink>> {
        let row = token::Entity::find()
            .filter(token::Column::TokenHash.eq(secret.hash()))
            .filter(token::Column::Purpose.eq(purpose.as_str()))
            .filter(token::Column::Kind.eq(LINK))
            .one(&self.db)
            .await
            .map_err(database)?;
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(VerificationStoreError::Clock)?;
        Ok(row.filter(|row| live(row, now)).map(|row| FoundLink {
            purpose: purpose.clone(),
            subject: VerificationSubject::stored(row.subject),
            target: VerificationTarget::stored(row.target, row.binding),
            issue_id: IssueId::stored(row.issue_id),
        }))
    }

    /// Consumes the link `found`, if it is still the live issue it found: locks the row, reads
    /// the clock, and returns the record of the consumed token, or `None` when it was consumed,
    /// superseded (a re-issue since [`Self::find_link`]), revoked or expired meanwhile.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`](crate::verification::VerificationStoreError::AccountNotHeld) when the link is for an account the
    /// transaction does not hold; [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and
    /// [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database).
    pub(crate) fn consume_link_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        found: FoundLink,
    ) -> impl Future<Output = Result<Option<VerificationRecord>>> {
        Self::consume_link_row(txn, &self.clock, found)
    }

    /// [`Self::consume_link_in`] with the store's clock as a [`TxnClock`]: it reads only after
    /// the row's lock, with its witness (#852).
    pub(super) async fn consume_link_row<H: Holder>(
        txn: &AuthTxn<'_, Token, H>,
        clock: &TxnClock,
        found: FoundLink,
    ) -> Result<Option<VerificationRecord>> {
        check_holder(txn, &found.subject)?;
        let db = &txn.transaction();
        let LockedOne::Found(row) = lock_existing(db, &found.purpose, &found.subject).await? else {
            log_consumed(&found.purpose, LINK, "rejected");
            return Ok(None);
        };
        let now = clock.now(&row).map_err(VerificationStoreError::Clock)?;
        let row = row.into_row();
        if !(row.kind == LINK && row.issue_id == found.issue_id.as_str() && live(&row, now)) {
            log_consumed(&found.purpose, LINK, "rejected");
            return Ok(None);
        }
        update_locked(&found.subject, &found.purpose)
            .col_expr(token::Column::ConsumedAt, Expr::value(Some(now)))
            .col_expr(token::Column::AttemptsLeft, Expr::value(0_i16))
            .exec(db)
            .await
            .map_err(database)?;
        log_consumed(&found.purpose, LINK, "accepted");
        Ok(Some(record(found.purpose, row)))
    }
}

/// The expiry of a link mailed again: `min(row's, now + lifetime, lifetime's not_after)`, written
/// when it is earlier than the row's, never later. `lifetime`'s bound is refused as for a new
/// link (a cap not after `now`).
async fn shorten_expiry(
    db: &impl InTransaction,
    purpose: &VerificationPurpose,
    subject: &VerificationSubject,
    row: &token::Model,
    now: DateTime<Utc>,
    lifetime: Lifetime,
) -> Result<DateTime<Utc>> {
    let latest = expiry(now, lifetime)?;
    if latest >= row.expires_at {
        return Ok(row.expires_at);
    }
    update_locked(subject, purpose)
        .col_expr(token::Column::ExpiresAt, Expr::value(latest))
        .exec(db)
        .await
        .map_err(database)?;
    Ok(latest)
}
