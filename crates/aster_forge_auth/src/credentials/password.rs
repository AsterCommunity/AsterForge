use std::sync::Arc;

use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerification, hash_password, verify_password,
};
use tokio::sync::{Semaphore, TryAcquireError};
use zeroize::Zeroizing;

use aster_forge_crypto::CryptoError;

use crate::credentials::PasswordHashConcurrency;

/// Redacted async password-work errors. Products map these at their own boundary.
#[derive(Debug, thiserror::Error)]
pub enum PasswordWorkError {
    /// No immediate execution permit is available. Only returned by
    /// [`PasswordHashRuntime::try_verify_password`](crate::credentials::PasswordHashRuntime::try_verify_password); queued
    /// verification waits for a permit instead.
    #[error("password work budget exhausted")]
    Busy,
    /// The execution semaphore was closed.
    #[error("password worker is closed")]
    Closed,
    /// The blocking job failed to join: it panicked or was cancelled. Its panic payload is not
    /// carried.
    #[error("password worker failed")]
    Worker,
    /// The synchronous cryptographic primitive rejected the operation.
    #[error("password cryptographic operation failed")]
    Crypto(#[from] CryptoError),
}
type Result<T> = std::result::Result<T, PasswordWorkError>;

/// A password hash [`PasswordHashRuntime::hash_password`] made. There is no other way to get one,
/// so it is always a hash of the configured policy, never a password or arbitrary text. A hash
/// read back from the product's column is plain text again: it may predate the policy or be
/// corrupt, and only the hash checks read it. `Debug` hides it.
///
/// ```compile_fail,E0423
/// let _ = aster_forge_auth::credentials::PasswordHash("password".to_owned());
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct PasswordHash(String);

impl PasswordHash {
    /// The hash in PHC string form.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The hash in PHC string form, for the product's column.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for PasswordHash {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PasswordHash(..)")
    }
}

/// Default number of concurrent memory-hard password jobs.
pub const DEFAULT_PASSWORD_HASH_MAX_CONCURRENCY: PasswordHashConcurrency =
    PasswordHashConcurrency::new::<2>();

/// Instance-owned blocking executor with a memory/CPU concurrency budget.
#[derive(Clone, Debug)]
pub struct PasswordHashRuntime {
    policy: PasswordHashPolicy,
    semaphore: Arc<Semaphore>,
}

/// What [`PasswordHashRuntime::verify_stored_or_dummy`] verified, in its one permit.
#[cfg(feature = "accounts")]
#[derive(Debug, Clone, Copy)]
pub(super) enum StoredHashCheck {
    /// The stored hash was verified.
    Stored(PasswordHashVerification),
    /// There was no stored hash; the dummy was verified instead.
    Dummy,
    /// The stored hash cannot be verified (malformed, another algorithm, over the verification
    /// limits); the dummy was verified instead, in the same permit.
    UnusableStored,
}

impl PasswordHashRuntime {
    /// Creates an executor running at most `max_concurrency` jobs at once, with the Forge
    /// default password policy.
    #[must_use]
    pub fn new(max_concurrency: PasswordHashConcurrency) -> Self {
        Self::with_policy(max_concurrency, PasswordHashPolicy::default())
    }

    /// Creates an executor running at most `max_concurrency` jobs at once, with `policy`.
    #[must_use]
    pub fn with_policy(
        max_concurrency: PasswordHashConcurrency,
        policy: PasswordHashPolicy,
    ) -> Self {
        Self {
            policy,
            // At most 64: far below Tokio's semaphore capacity.
            semaphore: Arc::new(Semaphore::new(max_concurrency.get::<usize>())),
        }
    }

    /// Waits for an execution permit.
    async fn acquire(&self) -> Result<tokio::sync::OwnedSemaphorePermit> {
        #[expect(
            clippy::map_err_ignore,
            reason = "tokio's `AcquireError` says only that the semaphore is closed, as `Closed` does"
        )]
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| PasswordWorkError::Closed)?;
        // A test parks a job here, the permit held: the budget is full while it waits.
        #[cfg(feature = "accounts")]
        aster_forge_db::pause_point!("password_hash.permit_acquired");
        Ok(permit)
    }

    /// Hashes a password on the blocking pool after acquiring an execution permit.
    ///
    /// # Errors
    /// Returns an error when the worker is closed, fails, or cannot hash the input.
    #[expect(
        clippy::map_err_ignore,
        reason = "a redacted error: the hashing job's panic payload is not carried"
    )]
    pub async fn hash_password(&self, password: &str) -> Result<PasswordHash> {
        let permit = self.acquire().await?;
        // The copy the blocking job owns is wiped when it ends.
        let password = Zeroizing::new(password.to_owned());
        let policy = self.policy;

        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            hash_password(&password, &policy)
        })
        .await
        .map_err(|_| PasswordWorkError::Worker)?
        .map(PasswordHash)
        .map_err(PasswordWorkError::from)
    }

    /// Fails immediately when the CPU/memory budget is occupied. The blocking
    /// job owns the permit, so cancellation cannot release capacity
    /// prematurely.
    ///
    /// Only use this for credential checks whose response time cannot leak
    /// account information, such as a static password shared by every request
    /// (a metrics endpoint). Account-sensitive paths — password login, or the
    /// dummy burns that mask unknown identifiers — must use
    /// [`Self::verify_password`] instead: under saturation this method returns
    /// [`PasswordWorkError::Busy`] right away while queued verifications keep
    /// waiting, and that response-time gap lets concurrent attackers probe
    /// whether an account exists.
    ///
    /// # Errors
    /// Returns `Busy` on saturation, or a worker/cryptographic error.
    pub async fn try_verify_password(
        &self,
        password: &str,
        stored_hash: &str,
    ) -> Result<PasswordHashVerification> {
        let permit = self
            .semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|error| match error {
                TryAcquireError::NoPermits => PasswordWorkError::Busy,
                TryAcquireError::Closed => PasswordWorkError::Closed,
            })?;
        self.verify_with_permit(password, stored_hash, permit).await
    }

    /// Verifies a password on the blocking pool after acquiring an execution
    /// permit, queueing until the budget is free.
    ///
    /// This is the default for account-sensitive verification, including dummy
    /// burns against a placeholder hash for unknown identifiers: known and
    /// unknown credentials share the same waiting semantics, so response
    /// timing does not reveal whether an account exists. Use the immediate
    /// [`Self::try_verify_password`] variant only when a `Busy` response
    /// cannot leak account information.
    ///
    /// # Errors
    /// Returns an error when the worker fails or the stored verifier is invalid.
    pub async fn verify_password(
        &self,
        password: &str,
        stored_hash: &str,
    ) -> Result<PasswordHashVerification> {
        let permit = self.acquire().await?;
        self.verify_with_permit(password, stored_hash, permit).await
    }

    /// Verifies `password` against `stored_hash`, or against `dummy_hash` when there is no stored
    /// hash or the stored hash cannot be verified, all on one queued permit and one blocking job.
    /// Every outcome therefore waits for the budget exactly once: an unusable stored hash cannot
    /// be told apart from an unknown account by how often it queues.
    ///
    /// # Errors
    /// Returns an error when the worker is closed or fails, or the dummy hash itself cannot be
    /// verified.
    #[cfg(feature = "accounts")]
    #[expect(
        clippy::map_err_ignore,
        reason = "a redacted error: the hashing job's panic payload is not carried"
    )]
    pub(super) async fn verify_stored_or_dummy(
        &self,
        password: &str,
        stored_hash: Option<&str>,
        dummy_hash: &str,
    ) -> Result<StoredHashCheck> {
        let permit = self.acquire().await?;
        // The copy the blocking job owns is wiped when it ends.
        let password = Zeroizing::new(password.to_owned());
        let stored_hash = stored_hash.map(str::to_owned);
        let dummy_hash = dummy_hash.to_owned();
        let policy = self.policy;

        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let dummy = |check| verify_password(&password, &dummy_hash, &policy).map(|_| check);
            match stored_hash.map(|stored| verify_password(&password, &stored, &policy)) {
                Some(Ok(verification)) => Ok(StoredHashCheck::Stored(verification)),
                Some(Err(_)) => dummy(StoredHashCheck::UnusableStored),
                None => dummy(StoredHashCheck::Dummy),
            }
        })
        .await
        .map_err(|_| PasswordWorkError::Worker)?
        .map_err(PasswordWorkError::from)
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "a redacted error: the hashing job's panic payload is not carried"
    )]
    async fn verify_with_permit(
        &self,
        password: &str,
        stored_hash: &str,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<PasswordHashVerification> {
        // The copy the blocking job owns is wiped when it ends.
        let password = Zeroizing::new(password.to_owned());
        let stored_hash = stored_hash.to_owned();
        let policy = self.policy;

        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            verify_password(&password, &stored_hash, &policy)
        })
        .await
        .map_err(|_| PasswordWorkError::Worker)?
        .map_err(PasswordWorkError::from)
    }
}

impl Default for PasswordHashRuntime {
    fn default() -> Self {
        Self::new(DEFAULT_PASSWORD_HASH_MAX_CONCURRENCY)
    }
}

#[cfg(test)]
mod tests;
