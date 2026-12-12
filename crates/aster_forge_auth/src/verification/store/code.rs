//! Codes: issuing one (never equal to the code it supersedes) and checking an input against it.

use sea_orm::sea_query::Expr;
use sea_orm::{EntityTrait as _, QueryFilter as _};

use aster_forge_db::lock::LockedOne;

use super::super::error::{Result, VerificationStoreError};
use super::super::policy::CodePolicy;
use super::super::secret::{IssueId, MALFORMED_CODE, code_input, fresh_code, generate_code};
use super::super::subject::{VerificationPurpose, VerificationSubject, VerificationTarget};
use super::{
    CODE, CodeVerdict, Issue, IssuedCode, VerificationTokenStore, check_holder, database,
    ensure_locked, key, live, lock_existing, log_consumed, record, token, write_issue,
};
use crate::AuthTxn;
use crate::stage::{Holder, Token};

impl VerificationTokenStore {
    /// Issues a code of `policy` for `purpose` and `subject`, superseding any token there. It
    /// expires at `min(now + policy's lifetime, its not_after)` (microseconds,
    /// [`Lifetime::not_after`](crate::verification::Lifetime::not_after) truncated to them), with `now` read from the store's
    /// clock after the row lock.
    ///
    /// Send the code only after the transaction call returned `Ok` (committed).
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`](crate::verification::VerificationStoreError::AccountNotHeld) for an account subject the transaction does
    /// not hold; [`VerificationStoreError::InvalidEntry`](crate::verification::VerificationStoreError::InvalidEntry) when the lifetime's cap is not after
    /// `now` (field [`VerificationField::NotAfter`](crate::verification::VerificationField::NotAfter));
    /// [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database). Return the
    /// error from the callback so the transaction rolls back; a timeout around this call too (see
    /// the type's docs), or the commit could keep a dead placeholder row.
    pub async fn issue_code_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        target: Option<&VerificationTarget>,
        policy: CodePolicy,
    ) -> Result<IssuedCode> {
        check_holder(txn, subject)?;
        let db = &txn.transaction();
        let ensured = ensure_locked(db, purpose, subject).await?;
        self.write_code(
            db,
            ensured,
            purpose,
            subject,
            target,
            policy,
            attempts(policy),
        )
        .await
    }

    /// [`Self::issue_code_in`] for an account's code mailed again to the same target (address and
    /// binding): the new code keeps the attempts the one it replaces had left, so mailing again
    /// never adds attempts. A code for another target starts with the policy's. `None` when none
    /// are left: nothing is written, and only a new target (a new sign-in) gets a code.
    #[cfg(feature = "mfa")]
    pub(crate) async fn reissue_code_in(
        &self,
        txn: &AuthTxn<'_, Token, crate::stage::AccountHeld>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        target: &VerificationTarget,
        policy: CodePolicy,
    ) -> Result<Option<IssuedCode>> {
        check_holder(txn, subject)?;
        let db = &txn.transaction();
        let ensured = ensure_locked(db, purpose, subject).await?;
        let same_target = ensured.kind == CODE
            && ensured.target.as_deref() == Some(target.value())
            && ensured.binding.as_deref() == target.binding();
        let attempts_left = if same_target {
            ensured.attempts_left
        } else {
            attempts(policy)
        };
        if attempts_left <= 0 {
            return Ok(None);
        }
        let issued = self
            .write_code(
                db,
                ensured,
                purpose,
                subject,
                Some(target),
                policy,
                attempts_left,
            )
            .await?;
        Ok(Some(issued))
    }

    /// Writes a new code over the row `ensured` locked, with `attempts_left`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the locked row, its key, the target, the policy and the attempts are one issue"
    )]
    async fn write_code(
        &self,
        db: &impl aster_forge_db::transaction::InTransaction,
        ensured: aster_forge_db::lock::Locked<'_, token::Model>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        target: Option<&VerificationTarget>,
        policy: CodePolicy,
        attempts_left: i16,
    ) -> Result<IssuedCode> {
        // Short codes can repeat: a new code equal to the superseded one (read under the lock;
        // the placeholder's random hash when there was none) would let the old message's code
        // verify for the new issue, so it is drawn again.
        let (token_hash, code) = fresh_code(
            Some(ensured.token_hash.as_str()),
            |code| self.code_key.hash(purpose, subject, code),
            || generate_code(policy),
        );
        let now = self
            .clock
            .now(&ensured)
            .map_err(VerificationStoreError::Clock)?;
        let issue_id = IssueId::generate();
        let issue = Issue {
            purpose,
            subject,
            kind: CODE,
            target,
            attempts: attempts_left,
            lifetime: policy.lifetime(),
        };
        let expires_at = write_issue(db, issue, now, token_hash, &issue_id).await?;
        Ok(IssuedCode {
            code,
            issue_id,
            expires_at,
        })
    }

    /// Checks `input` against the live code of `purpose` and `subject`: on a match the code is
    /// spent and [`CodeVerdict::Accepted`] carries its record. Anything else is
    /// [`CodeVerdict::Rejected`]; a wrong code, or a malformed one (anything but 6 to 10 ASCII
    /// digits, hashed as a fixed dummy so it costs the same), spends one attempt of a live code.
    ///
    /// **Commit after `Rejected`**: the spent attempt is a write of this transaction, so the
    /// attempt budget holds only if the callback returns `Ok` and the transaction commits.
    ///
    /// # Errors
    ///
    /// [`VerificationStoreError::AccountNotHeld`](crate::verification::VerificationStoreError::AccountNotHeld) for an account subject the transaction does
    /// not hold; [`VerificationStoreError::Clock`](crate::verification::VerificationStoreError::Clock) and [`VerificationStoreError::Database`](crate::verification::VerificationStoreError::Database).
    pub async fn consume_code_in<H: Holder>(
        &self,
        txn: &AuthTxn<'_, Token, H>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        input: &str,
    ) -> Result<CodeVerdict> {
        self.consume_code(txn, purpose, subject, input).await
    }

    /// [`Self::consume_code_in`] for an account's own code, at any stage after its lock: the
    /// second-factor step checks an email code at the `Mfa` stage, then completes the sign-in
    /// there. An account subject's rows are locked only under that account's lock (every store
    /// checks the holder), so where they sit in the lock order cannot deadlock two transactions.
    #[cfg(feature = "mfa")]
    pub(crate) async fn consume_account_code_in<S>(
        &self,
        txn: &AuthTxn<'_, S, crate::stage::AccountHeld>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        input: &str,
    ) -> Result<CodeVerdict> {
        self.consume_code(txn, purpose, subject, input).await
    }

    async fn consume_code<S, H: Holder>(
        &self,
        txn: &AuthTxn<'_, S, H>,
        purpose: &VerificationPurpose,
        subject: &VerificationSubject,
        input: &str,
    ) -> Result<CodeVerdict> {
        check_holder(txn, subject)?;
        let code = code_input(input);
        let hash = self
            .code_key
            .hash(purpose, subject, code.unwrap_or(MALFORMED_CODE));
        let db = &txn.transaction();
        let LockedOne::Found(row) = lock_existing(db, purpose, subject).await? else {
            log_consumed(purpose, CODE, CodeVerdict::Rejected.as_str());
            return Ok(CodeVerdict::Rejected);
        };
        let now = self
            .clock
            .now(&row)
            .map_err(VerificationStoreError::Clock)?;
        let row = row.into_row();
        if !(row.kind == CODE && live(&row, now)) {
            log_consumed(purpose, CODE, CodeVerdict::Rejected.as_str());
            return Ok(CodeVerdict::Rejected);
        }
        let matched = code.is_some()
            && aster_forge_crypto::constant_time_eq(hash.as_bytes(), row.token_hash.as_bytes());
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR2: an auth store write to convert to KeyOrdered or a one-row helper"
        )]
        let mut update = token::Entity::update_many().col_expr(
            token::Column::AttemptsLeft,
            Expr::value(row.attempts_left.saturating_sub(1)),
        );
        if matched {
            update = update.col_expr(token::Column::ConsumedAt, Expr::value(Some(now)));
        }
        update
            .filter(key(subject, purpose))
            .exec(db)
            .await
            .map_err(database)?;
        let verdict = if matched {
            CodeVerdict::Accepted(record(purpose.clone(), row))
        } else {
            CodeVerdict::Rejected
        };
        log_consumed(purpose, CODE, verdict.as_str());
        Ok(verdict)
    }
}

/// The attempts column of `policy`'s code.
fn attempts(policy: CodePolicy) -> i16 {
    policy.max_attempts().get::<i16>()
}
