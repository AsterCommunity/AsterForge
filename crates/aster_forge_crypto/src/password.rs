//! Argon2id password hashing and bounded verification.

use crate::{CryptoError, PasswordHashPolicyProblem, Result, UnsupportedPasswordHash};
use argon2::{
    Algorithm, Argon2, Params, Version,
    password_hash::{
        Error as PasswordHashError, PasswordHasher, PasswordVerifier,
        phc::{Output, PasswordHash},
    },
};

const ARGON2_VERSION: u32 = 19;
const PASSWORD_SALT_LENGTH: usize = 16;
const RFC_9106_SECOND_MEMORY_KIB: u32 = 64 * 1024;
const RFC_9106_SECOND_ITERATIONS: u32 = 3;
const RFC_9106_SECOND_PARALLELISM: u32 = 4;
const DEFAULT_PASSWORD_HASH_OUTPUT_LENGTH: usize = 32;

/// Argon2id work factor used when creating new password hashes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasswordHashWorkFactor {
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
    output_length: usize,
}

impl PasswordHashWorkFactor {
    /// Returns the RFC 9106 second recommended Argon2id profile.
    ///
    /// This uses 64 MiB of memory, three iterations, four lanes, and a 32-byte output.
    #[must_use]
    pub const fn rfc_9106_second_recommended() -> Self {
        Self {
            memory_kib: RFC_9106_SECOND_MEMORY_KIB,
            iterations: RFC_9106_SECOND_ITERATIONS,
            parallelism: RFC_9106_SECOND_PARALLELISM,
            output_length: DEFAULT_PASSWORD_HASH_OUTPUT_LENGTH,
        }
    }

    /// Creates a custom Argon2id work factor.
    ///
    /// # Errors
    ///
    /// Returns an error when the output length or Argon2 cost parameters fall outside the ranges
    /// accepted by the Argon2 implementation.
    pub fn new(
        memory_kib: u32,
        iterations: u32,
        parallelism: u32,
        output_length: usize,
    ) -> Result<Self> {
        let work_factor = Self {
            memory_kib,
            iterations,
            parallelism,
            output_length,
        };
        if !(Output::MIN_LENGTH..=Output::MAX_LENGTH).contains(&output_length) {
            return Err(policy_error(
                "output_length",
                PasswordHashPolicyProblem::OutOfRange {
                    min: Output::MIN_LENGTH,
                    max: Output::MAX_LENGTH,
                },
            ));
        }
        work_factor.params()?;
        Ok(work_factor)
    }

    /// Memory cost in KiB.
    #[must_use]
    pub const fn memory_kib(self) -> u32 {
        self.memory_kib
    }

    /// Number of Argon2 passes.
    #[must_use]
    pub const fn iterations(self) -> u32 {
        self.iterations
    }

    /// Number of Argon2 lanes.
    #[must_use]
    pub const fn parallelism(self) -> u32 {
        self.parallelism
    }

    /// Password-hash output length in bytes.
    #[must_use]
    pub const fn output_length(self) -> usize {
        self.output_length
    }

    fn params(self) -> Result<Params> {
        #[expect(
            clippy::map_err_ignore,
            reason = "the problem names the rejection, and argon2's error type stays out of the \
                      public API (R4)"
        )]
        let params = Params::new(
            self.memory_kib,
            self.iterations,
            self.parallelism,
            Some(self.output_length),
        )
        .map_err(|_| policy_error("work_factor", PasswordHashPolicyProblem::Argon2Rejected))?;
        Ok(params)
    }
}

impl Default for PasswordHashWorkFactor {
    fn default() -> Self {
        Self::rfc_9106_second_recommended()
    }
}

/// Absolute resource limits accepted when verifying a stored Argon2id PHC string.
///
/// Values below the current work factor remain valid for compatibility and are reported through
/// [`PasswordHashVerification::needs_rehash`]. Values above these limits are rejected before the
/// Argon2 work-memory allocation begins.
///
/// The defaults equal the current work factor exactly, so the limits are a ceiling over hashes
/// stronger than today's parameters. Raise them when the work factor rises; never lower them:
/// a hash stored under stronger parameters than a lowered limit allows is rejected
/// ([`CryptoError::PasswordHashVerificationLimit`]) on every verification, so its account can
/// no longer sign in — the correct password keeps failing. The limits are the product's
/// configuration (auth's `PasswordHashRuntime::with_policy` takes the policy), so raising them
/// back over the stored hash restores verification on the next sign-in; without that change,
/// the only recovery is an administrator password reset. The rehash path rehashes a hash when
/// any one parameter (memory, iterations, parallelism, output length) or the salt length is
/// below the current work factor, even when its other parameters are stronger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_field_names,
    reason = "The max prefix distinguishes verification ceilings from password hashing work factors."
)]
pub struct PasswordHashVerificationLimits {
    max_memory_kib: u32,
    max_iterations: u32,
    max_parallelism: u32,
    max_output_length: usize,
}

impl PasswordHashVerificationLimits {
    /// Creates custom absolute verification limits.
    ///
    /// # Errors
    ///
    /// Returns an error when any limit is below the Argon2 minimum or the output-length limit is
    /// outside the range accepted by the password-hash encoding.
    pub fn new(
        max_memory_kib: u32,
        max_iterations: u32,
        max_parallelism: u32,
        max_output_length: usize,
    ) -> Result<Self> {
        if max_memory_kib < Params::MIN_M_COST
            || max_iterations < Params::MIN_T_COST
            || max_parallelism < Params::MIN_P_COST
        {
            return Err(policy_error(
                "verification_limits",
                PasswordHashPolicyProblem::BelowArgon2Minimum,
            ));
        }
        if !(Output::MIN_LENGTH..=Output::MAX_LENGTH).contains(&max_output_length) {
            return Err(policy_error(
                "max_output_length",
                PasswordHashPolicyProblem::OutOfRange {
                    min: Output::MIN_LENGTH,
                    max: Output::MAX_LENGTH,
                },
            ));
        }

        Ok(Self {
            max_memory_kib,
            max_iterations,
            max_parallelism,
            max_output_length,
        })
    }

    /// Maximum accepted memory cost in KiB.
    #[must_use]
    pub const fn max_memory_kib(self) -> u32 {
        self.max_memory_kib
    }

    /// Maximum accepted number of Argon2 passes.
    #[must_use]
    pub const fn max_iterations(self) -> u32 {
        self.max_iterations
    }

    /// Maximum accepted number of Argon2 lanes.
    #[must_use]
    pub const fn max_parallelism(self) -> u32 {
        self.max_parallelism
    }

    /// Maximum accepted password-hash output length in bytes.
    #[must_use]
    pub const fn max_output_length(self) -> usize {
        self.max_output_length
    }
}

impl Default for PasswordHashVerificationLimits {
    fn default() -> Self {
        let work_factor = PasswordHashWorkFactor::rfc_9106_second_recommended();
        Self {
            max_memory_kib: work_factor.memory_kib,
            max_iterations: work_factor.iterations,
            max_parallelism: work_factor.parallelism,
            max_output_length: work_factor.output_length,
        }
    }
}

/// Password hashing and verification policy.
///
/// The work factor controls newly created hashes. Verification limits are a separate absolute
/// resource budget so products can accept bounded legacy or stronger hashes without allowing a
/// stored PHC string to request arbitrary memory or CPU time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasswordHashPolicy {
    work_factor: PasswordHashWorkFactor,
    verification_limits: PasswordHashVerificationLimits,
}

impl PasswordHashPolicy {
    /// Creates a validated password-hash policy.
    ///
    /// # Errors
    ///
    /// Returns an error when the work factor is invalid or exceeds any configured verification
    /// limit.
    pub fn new(
        work_factor: PasswordHashWorkFactor,
        verification_limits: PasswordHashVerificationLimits,
    ) -> Result<Self> {
        work_factor.params()?;
        ensure_policy_value_within_limit(
            "m",
            u64::from(work_factor.memory_kib),
            u64::from(verification_limits.max_memory_kib),
        )?;
        ensure_policy_value_within_limit(
            "t",
            u64::from(work_factor.iterations),
            u64::from(verification_limits.max_iterations),
        )?;
        ensure_policy_value_within_limit(
            "p",
            u64::from(work_factor.parallelism),
            u64::from(verification_limits.max_parallelism),
        )?;
        ensure_policy_value_within_limit(
            "output_length",
            usize_to_u64(work_factor.output_length),
            usize_to_u64(verification_limits.max_output_length),
        )?;

        Ok(Self {
            work_factor,
            verification_limits,
        })
    }

    /// Work factor used for newly created hashes.
    #[must_use]
    pub const fn work_factor(self) -> PasswordHashWorkFactor {
        self.work_factor
    }

    /// Absolute limits used before verifying stored hashes.
    #[must_use]
    pub const fn verification_limits(self) -> PasswordHashVerificationLimits {
        self.verification_limits
    }
}

impl Default for PasswordHashPolicy {
    fn default() -> Self {
        Self {
            work_factor: PasswordHashWorkFactor::rfc_9106_second_recommended(),
            verification_limits: PasswordHashVerificationLimits {
                max_memory_kib: RFC_9106_SECOND_MEMORY_KIB,
                max_iterations: RFC_9106_SECOND_ITERATIONS,
                max_parallelism: RFC_9106_SECOND_PARALLELISM,
                max_output_length: DEFAULT_PASSWORD_HASH_OUTPUT_LENGTH,
            },
        }
    }
}

/// Detailed result of password verification: one of three outcomes, so a mismatch that "needs
/// a rehash" cannot be expressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordHashVerification {
    /// The password does not match the stored hash.
    Mismatch,
    /// The password matches, and the hash uses the policy's work factor.
    Match,
    /// The password matches, and the hash should be replaced with one at the policy's work
    /// factor.
    MatchNeedsRehash,
}

impl PasswordHashVerification {
    /// Whether the password matched the stored hash.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        matches!(self, Self::Match | Self::MatchNeedsRehash)
    }

    /// Whether a matching password should be hashed again with the policy's work factor.
    #[must_use]
    pub const fn needs_rehash(self) -> bool {
        matches!(self, Self::MatchNeedsRehash)
    }
}

/// Hashes a password with `policy` and a fresh random salt. [`PasswordHashPolicy::default`] is
/// the RFC 9106 second recommended work factor.
///
/// # Errors
///
/// Returns an error when the policy's Argon2 parameters are invalid or the password-hash operation
/// fails.
pub fn hash_password(password: &str, policy: &PasswordHashPolicy) -> Result<String> {
    password_hasher(policy.work_factor)?
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|error| CryptoError::PasswordHashing(error.into()))
}

/// Verifies a password against a stored hash under `policy`, and reports whether a matching hash
/// needs to be hashed again with `policy`'s work factor ([`PasswordHashVerification::needs_rehash`]):
/// a caller that stores the new hash on a match upgrades old hashes as users sign in.
///
/// Malformed, unsupported, or over-budget hashes return an error. Only a genuine password
/// mismatch returns [`PasswordHashVerification::Mismatch`].
///
/// # Errors
///
/// Returns an error when the stored PHC string is malformed, unsupported, outside `policy`'s
/// verification limits, or the Argon2 verifier fails for a reason other than password mismatch.
pub fn verify_password(
    password: &str,
    hash: &str,
    policy: &PasswordHashPolicy,
) -> Result<PasswordHashVerification> {
    let parsed = PasswordHash::new(hash)
        .map_err(|error| CryptoError::MalformedPasswordHash(error.into()))?;
    let params = validate_stored_password_hash(&parsed, policy.verification_limits)?;
    let needs_rehash = password_hash_needs_rehash(&parsed, &params, policy.work_factor)?;

    match password_hasher(policy.work_factor)?.verify_password(password.as_bytes(), &parsed) {
        Ok(()) if needs_rehash => Ok(PasswordHashVerification::MatchNeedsRehash),
        Ok(()) => Ok(PasswordHashVerification::Match),
        Err(PasswordHashError::PasswordInvalid) => Ok(PasswordHashVerification::Mismatch),
        Err(error) => Err(CryptoError::PasswordHashing(error.into())),
    }
}

fn password_hasher(work_factor: PasswordHashWorkFactor) -> Result<Argon2<'static>> {
    Ok(Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        work_factor.params()?,
    ))
}

/// Validates a stored verifier without running Argon2 or allocating its work memory.
///
/// Forge-internal contract: used by `aster_forge_metrics` to validate the configured Basic auth
/// `password_hash` at startup. This is not a product API; its shape may change without a
/// CHANGELOG entry. Products validate stored hashes through `PasswordHashRuntime` in auth.
///
/// # Errors
/// Returns an error for malformed, unsupported or over-budget password verifiers.
#[doc(hidden)]
pub fn validate_password_hash(hash: &str, limits: PasswordHashVerificationLimits) -> Result<()> {
    let parsed = PasswordHash::new(hash)
        .map_err(|error| CryptoError::MalformedPasswordHash(error.into()))?;
    validate_stored_password_hash(&parsed, limits).map(|_| ())
}

fn validate_stored_password_hash(
    parsed: &PasswordHash,
    limits: PasswordHashVerificationLimits,
) -> Result<Params> {
    if parsed.algorithm.as_str() != "argon2id" {
        return Err(unsupported(UnsupportedPasswordHash::Algorithm));
    }
    if parsed.version != Some(ARGON2_VERSION) {
        return Err(unsupported(UnsupportedPasswordHash::Version));
    }
    if parsed.salt.is_none() {
        return Err(unsupported(UnsupportedPasswordHash::MissingSalt));
    }
    if parsed.hash.is_none() {
        return Err(unsupported(UnsupportedPasswordHash::MissingOutput));
    }

    let params = Params::try_from(parsed)
        .map_err(|error| CryptoError::InvalidPasswordHashParams(error.into()))?;
    if !params.keyid().is_empty() || !params.data().is_empty() {
        return Err(unsupported(UnsupportedPasswordHash::KeyIdOrData));
    }

    ensure_within_limit(
        "m",
        u64::from(params.m_cost()),
        u64::from(limits.max_memory_kib),
    )?;
    ensure_within_limit(
        "t",
        u64::from(params.t_cost()),
        u64::from(limits.max_iterations),
    )?;
    ensure_within_limit(
        "p",
        u64::from(params.p_cost()),
        u64::from(limits.max_parallelism),
    )?;
    ensure_within_limit(
        "output_length",
        usize_to_u64(
            params
                .output_len()
                .unwrap_or(DEFAULT_PASSWORD_HASH_OUTPUT_LENGTH),
        ),
        usize_to_u64(limits.max_output_length),
    )?;

    Ok(params)
}

fn password_hash_needs_rehash(
    parsed: &PasswordHash,
    params: &Params,
    current: PasswordHashWorkFactor,
) -> Result<bool> {
    let salt = parsed
        .salt
        .ok_or(unsupported(UnsupportedPasswordHash::MissingSalt))?;
    let salt_length = salt.as_ref().len();
    let output_length = params
        .output_len()
        .unwrap_or(DEFAULT_PASSWORD_HASH_OUTPUT_LENGTH);

    Ok(params.m_cost() < current.memory_kib
        || params.t_cost() < current.iterations
        || params.p_cost() < current.parallelism
        || output_length < current.output_length
        || salt_length < PASSWORD_SALT_LENGTH)
}

fn ensure_within_limit(parameter: &'static str, actual: u64, maximum: u64) -> Result<()> {
    if actual > maximum {
        Err(CryptoError::PasswordHashVerificationLimit {
            parameter,
            actual,
            maximum,
        })
    } else {
        Ok(())
    }
}

fn ensure_policy_value_within_limit(
    parameter: &'static str,
    actual: u64,
    maximum: u64,
) -> Result<()> {
    if actual > maximum {
        Err(policy_error(
            parameter,
            PasswordHashPolicyProblem::ExceedsVerificationLimit { actual, maximum },
        ))
    } else {
        Ok(())
    }
}

const fn policy_error(field: &'static str, problem: PasswordHashPolicyProblem) -> CryptoError {
    CryptoError::InvalidPasswordHashPolicy { field, problem }
}

const fn unsupported(problem: UnsupportedPasswordHash) -> CryptoError {
    CryptoError::UnsupportedPasswordHash(problem)
}

fn usize_to_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
