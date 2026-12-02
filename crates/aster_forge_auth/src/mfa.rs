//! Second-factor primitives: TOTP and recovery codes.
//!
//! - [`TotpSecret`] generates, encodes and seals TOTP secrets (RFC 6238:
//!   HMAC-SHA1, 6 digits, 30-second steps, the form every authenticator app
//!   supports) and builds the `otpauth://` provisioning URI.
//! - [`SecondFactorVerifier`] is the one way to check a code: it spends one
//!   attempt of the account's budget first, and only an admitted attempt
//!   reaches the product's store. A TOTP code of the current step or one
//!   step either side is accepted only if the product's [`TotpStepStore`]
//!   advances to its step, so a code never verifies twice, even
//!   concurrently; a recovery code is consumed through the product's
//!   [`RecoveryCodeStore`].
//! - [`RecoveryCodes`] generates single-use recovery codes (80 random bits
//!   each); only SHA-256 hashes are stored.
//!
//! # Storage decision
//!
//! Factors, recovery codes and the replay marker live in the product's own
//! tables, behind the two store traits: they belong to the product's account
//! (foreign keys, cascading deletes, admin reset, audit), and Forge has no
//! account table to hang them on. The traits state the one atomic operation
//! each needs, a conditional update the product implements in its
//! transaction.
//!
//! # Attempt budget
//!
//! A TOTP code is six digits, so attempts are budgeted per account, not per
//! source: whoever reaches this step already holds the password. The
//! verifier reserves an attempt with [`LoginBackoff::reserve`] on the
//! account's [`LoginBackoffKey::account_wide`] bucket before verifying:
//! counting comes first, so of a concurrent burst at most the remaining
//! budget is verified, and an attempt over the budget never touches the
//! store (it cannot advance a step and burn the owner's current code). An
//! accepted code clears the budget. Give the verifier its own `LoginBackoff`
//! namespace; a policy such as 5 attempts, then 15 minutes, matches the
//! usual budget.

use hmac::{Hmac, KeyInit as _, Mac as _};
use sha1::Sha1;
use zeroize::Zeroizing;

use aster_forge_crypto::{CryptoError, SecretSealer};

use crate::{
    BackoffAccount, Clock, LoginBackoff, LoginBackoffDecision, LoginBackoffKey, SystemClock,
};

/// Seconds per TOTP step.
pub const TOTP_STEP_SECONDS: i64 = 30;
/// Digits per TOTP code.
pub const TOTP_DIGITS: usize = 6;
/// Steps accepted on either side of the current one.
pub const TOTP_SKEW_STEPS: i64 = 1;
/// Bytes in a generated TOTP secret (160 bits, the HMAC-SHA1 block output).
pub const TOTP_SECRET_BYTES: usize = 20;
/// Shortest TOTP secret accepted (128 bits).
pub const MIN_TOTP_SECRET_BYTES: usize = 16;
/// Longest TOTP secret accepted.
pub const MAX_TOTP_SECRET_BYTES: usize = 64;
/// Characters in a recovery code (80 bits of base32).
pub const RECOVERY_CODE_CHARS: usize = 16;
/// Most recovery codes one generation may produce.
pub const MAX_RECOVERY_CODES: usize = 32;

const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const RECOVERY_CODE_GROUP: usize = 4;

/// Errors of the MFA primitives. Never carry secrets or codes.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MfaError {
    /// A TOTP secret was not valid base32 or had a length outside
    /// [`MIN_TOTP_SECRET_BYTES`]..=[`MAX_TOTP_SECRET_BYTES`].
    #[error("invalid TOTP secret")]
    InvalidSecret,
    /// A recovery-code count outside `1..=`[`MAX_RECOVERY_CODES`].
    #[error("invalid recovery code count")]
    InvalidCount,
    /// A provisioning-URI issuer or account label was empty or contained a
    /// colon.
    #[error("invalid provisioning label")]
    InvalidLabel,
    /// Sealing or opening a secret failed.
    #[error("TOTP secret envelope failed")]
    Envelope(#[source] CryptoError),
}

/// A TOTP secret. `Debug` never shows it; its memory is zeroed on drop.
#[derive(Clone)]
pub struct TotpSecret(Zeroizing<Vec<u8>>);

impl TotpSecret {
    /// A new random secret of [`TOTP_SECRET_BYTES`] from the operating
    /// system's generator.
    #[must_use]
    pub fn generate() -> Self {
        use rand::RngExt as _;
        let mut bytes = Zeroizing::new(vec![0_u8; TOTP_SECRET_BYTES]);
        rand::rng().fill(&mut bytes[..]);
        Self(bytes)
    }

    /// A secret from raw bytes.
    ///
    /// # Errors
    ///
    /// Returns [`MfaError::InvalidSecret`] for a length outside
    /// [`MIN_TOTP_SECRET_BYTES`]..=[`MAX_TOTP_SECRET_BYTES`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MfaError> {
        if !(MIN_TOTP_SECRET_BYTES..=MAX_TOTP_SECRET_BYTES).contains(&bytes.len()) {
            return Err(MfaError::InvalidSecret);
        }
        Ok(Self(Zeroizing::new(bytes.to_vec())))
    }

    /// A secret from unpadded RFC 4648 base32, ignoring surrounding and
    /// inner spaces and letter case (as users copy it from an enrollment
    /// screen).
    ///
    /// # Errors
    ///
    /// Returns [`MfaError::InvalidSecret`] for invalid base32 or a bad length.
    pub fn from_base32(encoded: &str) -> Result<Self, MfaError> {
        let normalized = Zeroizing::new(
            encoded
                .chars()
                .filter(|character| !character.is_whitespace())
                .map(|character| character.to_ascii_uppercase())
                .collect::<String>(),
        );
        let decoded = Zeroizing::new(
            data_encoding::BASE32_NOPAD
                .decode(normalized.as_bytes())
                .map_err(|_| MfaError::InvalidSecret)?,
        );
        Self::from_bytes(&decoded)
    }

    /// The secret as unpadded base32, for the enrollment screen.
    #[must_use]
    pub fn to_base32(&self) -> Zeroizing<String> {
        Zeroizing::new(data_encoding::BASE32_NOPAD.encode(&self.0))
    }

    /// The raw secret bytes.
    #[must_use]
    pub fn expose_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The `otpauth://totp/` URI an authenticator app enrolls from, with
    /// `issuer` (the product or site name) and `account` (what the user
    /// recognizes, such as a username) percent-encoded. Contains the secret:
    /// show it once, never log it.
    ///
    /// # Errors
    ///
    /// Returns [`MfaError::InvalidLabel`] when `issuer` or `account` is empty
    /// or contains a colon, which the Key URI Format reserves as the label
    /// separator (encoded or not).
    pub fn provisioning_uri(
        &self,
        issuer: &str,
        account: &str,
    ) -> Result<Zeroizing<String>, MfaError> {
        use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
        if [issuer, account]
            .iter()
            .any(|label| label.is_empty() || label.contains(':'))
        {
            return Err(MfaError::InvalidLabel);
        }
        let issuer = utf8_percent_encode(issuer, NON_ALPHANUMERIC).to_string();
        let account = utf8_percent_encode(account, NON_ALPHANUMERIC);
        Ok(Zeroizing::new(format!(
            "otpauth://totp/{issuer}:{account}?secret={}&issuer={issuer}&algorithm=SHA1&digits={TOTP_DIGITS}&period={TOTP_STEP_SECONDS}",
            self.to_base32().as_str()
        )))
    }

    /// Encrypts the secret for storage with the product's sealer (its MFA
    /// context and master key); `aad` binds it to its owner, such as
    /// `mfa_factor:<account id>:totp`.
    ///
    /// # Errors
    ///
    /// Returns [`MfaError::Envelope`] when encryption fails.
    pub fn seal(&self, sealer: &SecretSealer, aad: &[u8]) -> Result<String, MfaError> {
        sealer.seal(aad, &self.0).map_err(MfaError::Envelope)
    }

    /// Decrypts a stored secret. The flag reports that the previous master
    /// key opened it, so the product should seal it again.
    ///
    /// # Errors
    ///
    /// Returns [`MfaError::Envelope`] when no key opens it (wrong context,
    /// AAD or key) or the envelope is malformed, and
    /// [`MfaError::InvalidSecret`] when the plaintext is not a valid secret.
    pub fn open(
        sealer: &SecretSealer,
        aad: &[u8],
        envelope: &str,
    ) -> Result<(Self, bool), MfaError> {
        let opened = sealer.open(aad, envelope).map_err(MfaError::Envelope)?;
        let needs_reseal = opened.needs_reseal();
        Ok((Self::from_bytes(opened.plaintext())?, needs_reseal))
    }

    /// The code for `step`.
    fn code_at(&self, step: u64) -> Option<String> {
        let mut mac = Hmac::<Sha1>::new_from_slice(&self.0).ok()?;
        mac.update(&step.to_be_bytes());
        let digest = mac.finalize().into_bytes();
        let offset = usize::from(digest[digest.len() - 1] & 0x0f);
        let binary = u32::from_be_bytes([
            digest[offset] & 0x7f,
            digest[offset + 1],
            digest[offset + 2],
            digest[offset + 3],
        ]);
        Some(format!("{:06}", binary % 1_000_000))
    }

    /// The code for the step containing `now_unix`, for tests and fixtures;
    /// not a verification path.
    #[must_use]
    pub fn code_for_time(&self, now_unix: i64) -> Option<String> {
        let step = u64::try_from(now_unix.checked_div_euclid(TOTP_STEP_SECONDS)?).ok()?;
        self.code_at(step)
    }
}

impl std::fmt::Debug for TotpSecret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TotpSecret(..)")
    }
}

/// A TOTP time step (`unix seconds / 30`), the unit of replay protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TotpStep(i64);

impl TotpStep {
    /// A step from its stored value.
    #[must_use]
    pub const fn new(step: i64) -> Self {
        Self(step)
    }

    /// The stored value.
    #[must_use]
    pub const fn value(self) -> i64 {
        self.0
    }
}

/// Whether a second-factor code was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum FactorCheck {
    /// The code was valid and is now spent.
    Accepted,
    /// Malformed, wrong, replayed or already used; one response for all.
    Rejected,
}

/// What [`TotpStepStore::advance_step`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepAdvance {
    /// The step was later than the last accepted one and is now recorded.
    Advanced,
    /// The step was not later (a replay or an earlier code); nothing changed.
    NotLater,
}

/// What [`RecoveryCodeStore::consume`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryCodeUse {
    /// The account's unused code with that hash is now used.
    Consumed,
    /// The account has no unused code with that hash.
    Unavailable,
}

/// The product's replay marker for one TOTP factor.
///
/// Implement it over the factor row (for example a nullable `last_used_step`
/// column), inside the transaction that completes the second factor.
#[async_trait::async_trait]
pub trait TotpStepStore: Send + Sync {
    /// The product's error, returned unchanged.
    type Error: Send;

    /// Records `step` as used if, and only if, it is later than the last step
    /// accepted for this factor (or none was).
    ///
    /// Must be one atomic conditional update, such as
    /// `UPDATE factors SET last_used_step = :step WHERE id = :id AND
    /// (last_used_step IS NULL OR last_used_step < :step)`, answering
    /// [`StepAdvance::Advanced`] only for `rows_affected == 1`: two
    /// concurrent calls with the same step must not both advance.
    async fn advance_step(&self, step: TotpStep) -> Result<StepAdvance, Self::Error>;
}

/// Checks a TOTP `code` at `now_unix` and consumes its step.
///
/// The code may belong to the current step or [`TOTP_SKEW_STEPS`] either
/// side. Whitespace inside the code is ignored; anything else that is not
/// six ASCII digits is rejected without touching the store. A matching code
/// is accepted only if `store` advances to its step, so the same code (and
/// any code of an earlier step) never verifies twice. Returns
/// [`FactorCheck::Rejected`] for every kind of rejection. Products budget attempts separately (see the
/// module docs).
///
/// # Errors
///
/// Returns the store's error unchanged.
pub(crate) async fn verify_totp<S: TotpStepStore>(
    secret: &TotpSecret,
    code: &str,
    now_unix: i64,
    store: &S,
) -> Result<FactorCheck, S::Error> {
    let Some(step) = matching_step(secret, code, now_unix) else {
        return Ok(FactorCheck::Rejected);
    };
    Ok(match store.advance_step(step).await? {
        StepAdvance::Advanced => FactorCheck::Accepted,
        StepAdvance::NotLater => FactorCheck::Rejected,
    })
}

/// The step `code` belongs to within the skew window, if any; earlier steps
/// win when a code matches several.
fn matching_step(secret: &TotpSecret, code: &str, now_unix: i64) -> Option<TotpStep> {
    let code: Zeroizing<String> =
        Zeroizing::new(code.chars().filter(|c| !c.is_whitespace()).collect());
    if code.len() != TOTP_DIGITS || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if now_unix < 0 {
        return None;
    }
    let current = now_unix / TOTP_STEP_SECONDS;
    (current.saturating_sub(TOTP_SKEW_STEPS)..=current.saturating_add(TOTP_SKEW_STEPS))
        .filter(|step| *step >= 0)
        .find(|step| {
            u64::try_from(*step)
                .ok()
                .and_then(|step| secret.code_at(step))
                .is_some_and(|candidate| constant_time_eq(candidate.as_bytes(), code.as_bytes()))
        })
        .map(TotpStep)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

/// The SHA-256 of a normalized recovery code, as stored.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RecoveryCodeHash(String);

impl RecoveryCodeHash {
    /// Hashes user input: whitespace and `-` are ignored and letters
    /// uppercased; `None` when the rest is not [`RECOVERY_CODE_CHARS`]
    /// base32 characters, so malformed input never reaches the store.
    #[must_use]
    pub fn from_input(input: &str) -> Option<Self> {
        let normalized: Zeroizing<String> = Zeroizing::new(
            input
                .chars()
                .filter(|character| !character.is_whitespace() && *character != '-')
                .map(|character| character.to_ascii_uppercase())
                .collect(),
        );
        if normalized.len() != RECOVERY_CODE_CHARS
            || !normalized
                .bytes()
                .all(|byte| BASE32_ALPHABET.contains(&byte))
        {
            return None;
        }
        Some(Self::of_normalized(&normalized))
    }

    /// A hash from its stored hex form.
    #[must_use]
    pub const fn from_stored(hex: String) -> Self {
        Self(hex)
    }

    /// The lowercase hex digest to store or look up.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn of_normalized(normalized: &str) -> Self {
        Self(aster_forge_crypto::sha256_hex(
            format!("aster-forge-recovery-code\n{normalized}").as_bytes(),
        ))
    }
}

impl std::fmt::Debug for RecoveryCodeHash {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RecoveryCodeHash(..)")
    }
}

/// A freshly generated set of recovery codes: show [`codes`](Self::codes)
/// to the user once, store [`hashes`](Self::hashes), replacing every earlier
/// code of the account.
#[must_use = "the plaintext codes exist only here"]
pub struct RecoveryCodes {
    codes: Vec<Zeroizing<String>>,
    hashes: Vec<RecoveryCodeHash>,
}

impl RecoveryCodes {
    /// `count` codes of [`RECOVERY_CODE_CHARS`] random base32 characters,
    /// shown as `XXXX-XXXX-XXXX-XXXX`. Codes are distinct.
    ///
    /// # Errors
    ///
    /// Returns [`MfaError::InvalidCount`] for a count outside
    /// `1..=`[`MAX_RECOVERY_CODES`].
    pub fn generate(count: usize) -> Result<Self, MfaError> {
        use rand::RngExt as _;
        if !(1..=MAX_RECOVERY_CODES).contains(&count) {
            return Err(MfaError::InvalidCount);
        }
        let mut rng = rand::rng();
        let mut codes: Vec<Zeroizing<String>> = Vec::with_capacity(count);
        let mut hashes = Vec::with_capacity(count);
        while codes.len() < count {
            let normalized: Zeroizing<String> = Zeroizing::new(
                (0..RECOVERY_CODE_CHARS)
                    .map(|_| char::from(BASE32_ALPHABET[rng.random_range(0..32_usize)]))
                    .collect(),
            );
            let hash = RecoveryCodeHash::of_normalized(&normalized);
            if hashes.contains(&hash) {
                continue;
            }
            let display = normalized
                .as_bytes()
                .chunks(RECOVERY_CODE_GROUP)
                .map(|group| group.iter().copied().map(char::from).collect::<String>())
                .collect::<Vec<_>>()
                .join("-");
            codes.push(Zeroizing::new(display));
            hashes.push(hash);
        }
        Ok(Self { codes, hashes })
    }

    /// The codes to show, in display form.
    #[must_use]
    pub fn codes(&self) -> Vec<&str> {
        self.codes.iter().map(|code| code.as_str()).collect()
    }

    /// The hashes to store, in the same order.
    #[must_use]
    pub fn hashes(&self) -> &[RecoveryCodeHash] {
        &self.hashes
    }
}

impl std::fmt::Debug for RecoveryCodes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RecoveryCodes")
            .field("count", &self.codes.len())
            .finish_non_exhaustive()
    }
}

/// The product's recovery codes of one account.
#[async_trait::async_trait]
pub trait RecoveryCodeStore: Send + Sync {
    /// The product's error, returned unchanged.
    type Error: Send;

    /// Marks the account's unused code with `hash` used.
    ///
    /// Must be one atomic conditional update, such as
    /// `UPDATE recovery_codes SET used_at = :now WHERE account_id = :id AND
    /// code_hash = :hash AND used_at IS NULL`, answering
    /// [`RecoveryCodeUse::Consumed`] only for `rows_affected == 1`, so a code
    /// is consumed at most once, even concurrently, and never for another
    /// account.
    async fn consume(&self, hash: &RecoveryCodeHash) -> Result<RecoveryCodeUse, Self::Error>;
}

/// Consumes the recovery code the user typed. Returns
/// [`FactorCheck::Rejected`] for malformed input (without touching the
/// store), unknown and already used codes.
///
/// # Errors
///
/// Returns the store's error unchanged.
pub(crate) async fn verify_recovery_code<S: RecoveryCodeStore>(
    input: &str,
    store: &S,
) -> Result<FactorCheck, S::Error> {
    let Some(hash) = RecoveryCodeHash::from_input(input) else {
        return Ok(FactorCheck::Rejected);
    };
    Ok(match store.consume(&hash).await? {
        RecoveryCodeUse::Consumed => FactorCheck::Accepted,
        RecoveryCodeUse::Unavailable => FactorCheck::Rejected,
    })
}

/// Result of a second-factor check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum SecondFactorOutcome {
    /// The code was valid and is now spent; the account's budget is cleared.
    Accepted,
    /// Malformed, wrong, replayed or already used; one response for all. The
    /// attempt counted toward the budget.
    Rejected,
    /// The account's budget is spent: nothing was verified and the store was
    /// not touched. Answer `429` with `Retry-After`.
    Backoff {
        /// Whole seconds until the next attempt is admitted.
        retry_after_seconds: u64,
    },
}

/// Checks second factors in the one safe order: reserve an attempt of the
/// account's budget, then verify. Construct one per process over a
/// [`LoginBackoff`] in its own namespace and share clones.
#[derive(Clone, Debug)]
pub struct SecondFactorVerifier<C = SystemClock> {
    budget: LoginBackoff<C>,
}

impl<C: Clock> SecondFactorVerifier<C> {
    /// A verifier over the account budget `budget` (use
    /// [`LoginBackoff::disabled`] when rate limiting is off).
    #[must_use]
    pub const fn new(budget: LoginBackoff<C>) -> Self {
        Self { budget }
    }

    /// Checks a TOTP `code` of `account` at `now_unix` against `secret`,
    /// consuming its step through `store` (see [`TotpStepStore`]).
    ///
    /// # Errors
    ///
    /// Returns the store's error unchanged; the attempt stays counted.
    pub async fn verify_totp<S: TotpStepStore>(
        &self,
        account: &BackoffAccount,
        secret: &TotpSecret,
        code: &str,
        now_unix: i64,
        store: &S,
    ) -> Result<SecondFactorOutcome, S::Error> {
        self.admitted(account, async || {
            verify_totp(secret, code, now_unix, store).await
        })
        .await
    }

    /// Consumes the recovery code `input` of `account` through `store` (see
    /// [`RecoveryCodeStore`]).
    ///
    /// # Errors
    ///
    /// Returns the store's error unchanged; the attempt stays counted.
    pub async fn verify_recovery_code<S: RecoveryCodeStore>(
        &self,
        account: &BackoffAccount,
        input: &str,
        store: &S,
    ) -> Result<SecondFactorOutcome, S::Error> {
        self.admitted(account, async || verify_recovery_code(input, store).await)
            .await
    }

    async fn admitted<E>(
        &self,
        account: &BackoffAccount,
        check: impl AsyncFnOnce() -> Result<FactorCheck, E>,
    ) -> Result<SecondFactorOutcome, E> {
        let key = LoginBackoffKey::account_wide(account);
        if let LoginBackoffDecision::Backoff {
            retry_after_seconds,
        } = self.budget.reserve(&key).await
        {
            return Ok(SecondFactorOutcome::Backoff {
                retry_after_seconds,
            });
        }
        match check().await? {
            FactorCheck::Accepted => {
                self.budget.record_success(&key).await;
                Ok(SecondFactorOutcome::Accepted)
            }
            FactorCheck::Rejected => Ok(SecondFactorOutcome::Rejected),
        }
    }
}

#[cfg(test)]
mod tests;
