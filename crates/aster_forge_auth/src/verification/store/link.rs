//! Links: planning and mailing one (the live link again, or a new one), finding one by its
//! secret and consuming it.

use aster_forge_db::clock::WaitBound;
use aster_forge_db::lock::LockedOne;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

use super::super::error::Result;
use super::super::policy::Lifetime;
use super::super::secret::{IssueId, LinkSecret};
use super::super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};
use super::{
    FoundLink, Issue, IssuedLink, LINK, LinkPlan, VerificationRecord, VerificationTokenStore,
    check_holder, clock_error, database, ensure_locked, key, live, lock_existing, log_consumed,
    record, token, write_issue,
};
use crate::AuthTxn;
use crate::account::stage::{Holder, Token};

impl VerificationTokenStore {
    /// What [`Self::mail_link_in`] is to do for `purpose`, `subject` and `target`: mail the live
    /// link again, or issue a new one. It mails it again only when the link
    ///
    /// - is live, with more than half of its lifetime (issue to expiry) left;
    /// - has the same target and binding, compared exactly: a change of either always issues a
    ///   new link;
    /// - derives from the store's [`LinkKey`](crate::verification::LinkKey): after a key change it no longer does, and a new
    ///   link is issued.
    ///
    /// Call it in the transaction holding the account (for an account subject), before the
    /// product's mail allowance, which counts a link mailed again apart from a new one. It reads
    /// the token without locking it: only a transaction holding the account writes an account's
    /// tokens. Its clock reading takes no lock; [`Self::mail_link_in`] checks again under the
    /// row's lock.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`](crate::verification::VerificationStoreError::AccountNotHeld) for an account subject the transaction does
    /// not hold; [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database).
    pub async fn plan_link_in<S, H: Holder>(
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
            .map_err(clock_error)?;
        let again = row
            .filter(|row| {
                let left = row.expires_at - now;
                self.is_mailable(row, purpose, subject, target, now)
                    && left > (row.expires_at - row.issued_at) / 2
            })
            .map(|row| IssueId::stored(row.issue_id));
        Ok(LinkPlan {
            purpose: purpose.clone(),
            subject: subject.clone(),
            target: target.cloned(),
            again,
        })
    }

    /// Mails a link as `plan` says: the live link again when it is still the issue the plan read
    /// and still live under the row's lock (its expiry unchanged), or else a new link, superseding
    /// any token there. A new link expires at `min(now + lifetime, lifetime's not_after)`
    /// (microseconds, [`Lifetime::not_after`] truncated to them), with `now` read from the
    /// store's clock after the row lock. [`IssuedLink::is_repeat`] tells which it was.
    ///
    /// Mail the secret only after the transaction call returned `Ok` (committed). Give each mail
    /// an idempotency key of its own, not the [`IssueId`]: a link mailed again has the same one.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`](crate::verification::VerificationStoreError::AccountNotHeld) for an account subject the transaction does
    /// not hold; [`VerificationStoreError::InvalidEntry`](crate::verification::VerificationStoreError::InvalidEntry) when the lifetime's cap is not after `now`
    /// (field [`VerificationField::NotAfter`](crate::verification::VerificationField::NotAfter)); [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and
    /// [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database). Return the error from the callback so the
    /// transaction rolls back; a timeout around this call too (see the type's docs), or the
    /// commit could keep a dead placeholder row. [`Self::issue_code_in`] writes the same way.
    pub async fn mail_link_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        plan: LinkPlan,
        lifetime: Lifetime,
    ) -> Result<IssuedLink> {
        let LinkPlan {
            purpose,
            subject,
            target,
            again,
        } = plan;
        let (purpose, subject, target) = (&purpose, &subject, target.as_ref());
        check_holder(txn, subject)?;
        let db = &txn.transaction();
        let ensured = ensure_locked(db, purpose, subject).await?;
        let now = self.clock.now(&ensured).map_err(clock_error)?;
        if let Some(again) = again
            && ensured.issue_id == again.as_str()
            && self.is_mailable(&ensured, purpose, subject, target, now)
        {
            aster_forge_logging::debug!(
                purpose = purpose.as_str(),
                "verification link mailed again"
            );
            return Ok(IssuedLink {
                secret: LinkSecret::derive(&self.link_key, purpose, subject, &again),
                issue_id: again,
                expires_at: ensured.expires_at,
                repeat: true,
            });
        }
        let issue_id = IssueId::generate();
        let secret = LinkSecret::derive(&self.link_key, purpose, subject, &issue_id);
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
            issue_id,
            expires_at,
            repeat: false,
        })
    }

    /// Whether `row` holds a live link of `target` whose secret this store derives.
    fn is_mailable(
        &self,
        row: &token::Model,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        target: Option<&VerificationTarget>,
        now: DateTime<Utc>,
    ) -> bool {
        let same_target = row.target.as_deref() == target.map(VerificationTarget::value)
            && row.binding.as_deref() == target.and_then(VerificationTarget::binding);
        let issue_id = IssueId::stored(row.issue_id.clone());
        row.kind == LINK
            && live(row, now)
            && same_target
            && aster_forge_crypto::constant_time_eq(
                LinkSecret::derive(&self.link_key, purpose, subject, &issue_id)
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
    pub async fn find_link(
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
            .map_err(clock_error)?;
        Ok(row.filter(|row| live(row, now)).map(|row| FoundLink {
            purpose: purpose.clone(),
            subject: VerificationSubject::stored(row.subject),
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
    pub async fn consume_link_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        found: FoundLink,
    ) -> Result<Option<VerificationRecord>> {
        check_holder(txn, &found.subject)?;
        let db = &txn.transaction();
        let LockedOne::Found(row) = lock_existing(db, &found.purpose, &found.subject).await? else {
            log_consumed(&found.purpose, LINK, "rejected");
            return Ok(None);
        };
        let now = self.clock.now(&row).map_err(clock_error)?;
        let row = row.into_row();
        if !(row.kind == LINK && row.issue_id == found.issue_id.as_str() && live(&row, now)) {
            log_consumed(&found.purpose, LINK, "rejected");
            return Ok(None);
        }
        token::Entity::update_many()
            .col_expr(token::Column::ConsumedAt, Expr::value(Some(now)))
            .col_expr(token::Column::AttemptsLeft, Expr::value(0_i16))
            .filter(key(&found.subject, &found.purpose))
            .exec(db)
            .await
            .map_err(database)?;
        log_consumed(&found.purpose, LINK, "accepted");
        Ok(Some(record(found.purpose, row)))
    }
}
