//! Bounded settings ([`Bounded`]): a duration or a count the auth APIs take from product
//! configuration, with its range in its type.
//!
//! Every setting is [`Bounded<S>`] over a marker type `S` that names the setting and holds its
//! range ([`BoundedSetting`]). A value exists only inside the range, so an API that takes one never
//! checks it again, and a product can't hand Forge an unchecked number:
//!
//! - a constant is built with [`Bounded::secs`] (a duration) or [`Bounded::new`] (a count), and a
//!   value out of range does not compile;
//! - a configured value is parsed into the type where it is loaded or saved
//!   ([`TryFrom<u32>`], [`FromStr`] for a stored string, and deserialization), and refused there
//!   with a [`SettingError`] that names the setting.
//!
//! ```
//! # #[cfg(feature = "jwt")]
//! # fn main() -> Result<(), aster_forge_auth::SettingError> {
//! use aster_forge_auth::TokenLifetime;
//!
//! const ACCESS: TokenLifetime = TokenLifetime::secs::<900>();
//! let configured: TokenLifetime = "604800".parse()?;
//! assert_eq!((ACCESS.as_secs(), configured.as_secs()), (900, 604_800));
//! assert!("0".parse::<TokenLifetime>().is_err());
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "jwt"))]
//! # fn main() {}
//! ```

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::str::FromStr;
use std::time::Duration;

/// A setting's range and name. Implemented only by Forge's marker types (the trait is sealed):
/// the bounds are Forge's guarantees, not the product's.
pub trait BoundedSetting: sealed::Sealed {
    /// The smallest value.
    const MIN: u32;
    /// The largest value.
    const MAX: u32;
    /// The setting, for [`SettingError`].
    const SETTING: AuthSetting;
}

/// A setting counted in whole seconds: built with [`Bounded::secs`].
pub trait DurationSetting: BoundedSetting {}

/// A setting that counts something other than time: built with [`Bounded::new`].
pub trait CountSetting: BoundedSetting {}

pub(crate) mod sealed {
    /// Seals [`super::BoundedSetting`].
    pub trait Sealed {}
}

/// A value of the setting `S`, inside `S::MIN..=S::MAX`. See the [module](self) documentation.
pub struct Bounded<S: BoundedSetting>(u32, PhantomData<fn() -> S>);

impl<S: BoundedSetting> Bounded<S> {
    /// The value, checked against the range.
    const fn checked(value: u32) -> Result<Self, SettingError> {
        if value < S::MIN || value > S::MAX {
            return Err(SettingError {
                setting: S::SETTING,
                problem: SettingProblem::OutOfRange {
                    min: S::MIN,
                    max: S::MAX,
                },
            });
        }
        Ok(Self(value, PhantomData))
    }

    /// The value, for a constant `N` the compiler has checked.
    const fn constant<const N: u32>() -> Self {
        const { assert!(S::MIN <= N && N <= S::MAX, "the value is outside the setting's range") };
        Self(N, PhantomData)
    }
}

impl<S: DurationSetting> Bounded<S> {
    /// A constant of `N` seconds; a value out of range does not compile.
    #[must_use]
    pub const fn secs<const N: u32>() -> Self {
        Self::constant::<N>()
    }

    /// The value in seconds.
    #[must_use]
    pub const fn as_secs(self) -> u32 {
        self.0
    }

    /// The value as a [`Duration`].
    #[must_use]
    pub fn as_duration(self) -> Duration {
        Duration::from_secs(u64::from(self.0))
    }
}

impl<S: CountSetting> Bounded<S> {
    /// A constant `N`; a value out of range does not compile.
    #[must_use]
    pub const fn new<const N: u32>() -> Self {
        Self::constant::<N>()
    }

    /// The value.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl<S: BoundedSetting> TryFrom<u32> for Bounded<S> {
    type Error = SettingError;

    fn try_from(value: u32) -> Result<Self, SettingError> {
        Self::checked(value)
    }
}

impl<S: BoundedSetting> From<Bounded<S>> for u32 {
    fn from(value: Bounded<S>) -> Self {
        value.0
    }
}

/// A stored setting: a decimal number, surrounding whitespace ignored.
impl<S: BoundedSetting> FromStr for Bounded<S> {
    type Err = SettingError;

    fn from_str(value: &str) -> Result<Self, SettingError> {
        let value = value.trim().parse::<u32>().map_err(|_| SettingError {
            setting: S::SETTING,
            problem: SettingProblem::NotANumber,
        })?;
        Self::checked(value)
    }
}

/// The number, as [`FromStr`] reads it back.
impl<S: BoundedSetting> fmt::Display for Bounded<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl<S: BoundedSetting> fmt::Debug for Bounded<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("Bounded")
            .field(&S::SETTING)
            .field(&self.0)
            .finish()
    }
}

impl<S: BoundedSetting> Clone for Bounded<S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: BoundedSetting> Copy for Bounded<S> {}

impl<S: BoundedSetting> PartialEq for Bounded<S> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<S: BoundedSetting> Eq for Bounded<S> {}

impl<S: BoundedSetting> PartialOrd for Bounded<S> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<S: BoundedSetting> Ord for Bounded<S> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl<S: BoundedSetting> Hash for Bounded<S> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

/// A number, refused outside the range while deserializing.
impl<'de, S: BoundedSetting> serde::Deserialize<'de> for Bounded<S> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::checked(u32::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl<S: BoundedSetting> serde::Serialize for Bounded<S> {
    fn serialize<Ser: serde::Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        serializer.serialize_u32(self.0)
    }
}

/// The bounded settings of the auth crate: which one a [`SettingError`] refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthSetting {
    /// An access or refresh token's lifetime (`TokenLifetime`).
    TokenLifetime,
    /// The clock skew a JWT verifier accepts (`JwtLeeway`).
    JwtLeeway,
    /// The largest JWT issued or parsed (`TokenBytes`).
    TokenBytes,
    /// The window in which a refresh replay counts as stale
    /// (`ReuseWindow`).
    ReuseWindow,
    /// The refresh requests one instance serializes at once
    /// (`RefreshConcurrency`).
    RefreshConcurrency,
    /// The password hash jobs one instance runs at once
    /// (`PasswordHashConcurrency`).
    PasswordHashConcurrency,
    /// The failures that start a login backoff
    /// (`BackoffThreshold`).
    BackoffThreshold,
    /// A login backoff window or delay (`BackoffSeconds`).
    BackoffSeconds,
    /// The longest identifier or password a credential check reads
    /// (`InputBytes`).
    InputBytes,
    /// A verification link's or code's lifetime (`verification::TokenTtl`).
    VerificationTokenTtl,
    /// A send cooldown (`verification::CooldownPeriod`).
    CooldownPeriod,
    /// The digits of a verification code (`verification::CodeDigits`).
    CodeDigits,
    /// The attempts a verification code allows (`verification::CodeAttempts`).
    CodeAttempts,
    /// The recovery codes one replacement issues (`mfa::RecoveryCodeCount`).
    RecoveryCodeCount,
}

impl AuthSetting {
    /// The setting's name, in the unit it counts.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TokenLifetime => "token lifetime (seconds)",
            Self::JwtLeeway => "JWT leeway (seconds)",
            Self::TokenBytes => "JWT size (bytes)",
            Self::ReuseWindow => "refresh reuse window (seconds)",
            Self::RefreshConcurrency => "refresh concurrency",
            Self::PasswordHashConcurrency => "password hash concurrency",
            Self::BackoffThreshold => "login backoff threshold",
            Self::BackoffSeconds => "login backoff window or delay (seconds)",
            Self::InputBytes => "credential input size (bytes)",
            Self::VerificationTokenTtl => "verification token lifetime (seconds)",
            Self::CooldownPeriod => "cooldown period (seconds)",
            Self::CodeDigits => "verification code digits",
            Self::CodeAttempts => "verification code attempts",
            Self::RecoveryCodeCount => "recovery code count",
        }
    }
}

impl fmt::Display for AuthSetting {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Why a [`SettingError`] refused a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingProblem {
    /// The number is outside the setting's range.
    OutOfRange {
        /// The smallest allowed value.
        min: u32,
        /// The largest allowed value.
        max: u32,
    },
    /// The stored text is not a whole number that fits 32 bits.
    NotANumber,
}

impl fmt::Display for SettingProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange { min, max } => write!(formatter, "must be between {min} and {max}"),
            Self::NotANumber => formatter.write_str("must be a whole number"),
        }
    }
}

/// A configured value refused by its setting's range. Its `Display` names the setting and the
/// range, never the refused text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{setting} {problem}")]
pub struct SettingError {
    setting: AuthSetting,
    problem: SettingProblem,
}

impl SettingError {
    /// The refused setting.
    #[must_use]
    pub const fn setting(&self) -> AuthSetting {
        self.setting
    }

    /// Why it was refused.
    #[must_use]
    pub const fn problem(&self) -> SettingProblem {
        self.problem
    }
}

// The settings. Each marker is uninhabited: it only names a setting and its range.

/// An access or refresh token's lifetime: 1 second to 365 days. A token issued at any time the clock can read
/// expires at a representable time, so issuing never fails on the lifetime.
#[cfg(feature = "jwt")]
#[derive(Debug)]
pub enum TokenLifetimeBounds {}

#[cfg(feature = "jwt")]
impl sealed::Sealed for TokenLifetimeBounds {}

#[cfg(feature = "jwt")]
impl BoundedSetting for TokenLifetimeBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 365 * 24 * 60 * 60;
    const SETTING: AuthSetting = AuthSetting::TokenLifetime;
}

#[cfg(feature = "jwt")]
impl DurationSetting for TokenLifetimeBounds {}

/// A value of [`TokenLifetimeBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::TokenLifetime = aster_forge_auth::TokenLifetime::secs::<31536001>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::TokenLifetime = aster_forge_auth::TokenLifetime::secs::<0>();
/// ```
#[cfg(feature = "jwt")]
pub type TokenLifetime = Bounded<TokenLifetimeBounds>;

/// The clock skew a JWT verifier accepts: 0 to 300 seconds.
#[cfg(feature = "jwt")]
#[derive(Debug)]
pub enum JwtLeewayBounds {}

#[cfg(feature = "jwt")]
impl sealed::Sealed for JwtLeewayBounds {}

#[cfg(feature = "jwt")]
impl BoundedSetting for JwtLeewayBounds {
    const MIN: u32 = 0;
    const MAX: u32 = 5 * 60;
    const SETTING: AuthSetting = AuthSetting::JwtLeeway;
}

#[cfg(feature = "jwt")]
impl DurationSetting for JwtLeewayBounds {}

/// A value of [`JwtLeewayBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::JwtLeeway = aster_forge_auth::JwtLeeway::secs::<301>();
/// ```
#[cfg(feature = "jwt")]
pub type JwtLeeway = Bounded<JwtLeewayBounds>;

/// The largest JWT a signer issues or a verifier parses: 1 KiB to 64 KiB.
#[cfg(feature = "jwt")]
#[derive(Debug)]
pub enum TokenBytesBounds {}

#[cfg(feature = "jwt")]
impl sealed::Sealed for TokenBytesBounds {}

#[cfg(feature = "jwt")]
impl BoundedSetting for TokenBytesBounds {
    const MIN: u32 = 1024;
    const MAX: u32 = 64 * 1024;
    const SETTING: AuthSetting = AuthSetting::TokenBytes;
}

#[cfg(feature = "jwt")]
impl CountSetting for TokenBytesBounds {}

/// A value of [`TokenBytesBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::TokenBytes = aster_forge_auth::TokenBytes::new::<65537>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::TokenBytes = aster_forge_auth::TokenBytes::new::<1023>();
/// ```
#[cfg(feature = "jwt")]
pub type TokenBytes = Bounded<TokenBytesBounds>;

/// How long after a rotation a replay of the previous refresh token counts as stale rather than
/// reuse: 1 to 300 seconds.
#[cfg(feature = "jwt")]
#[derive(Debug)]
pub enum ReuseWindowBounds {}

#[cfg(feature = "jwt")]
impl sealed::Sealed for ReuseWindowBounds {}

#[cfg(feature = "jwt")]
impl BoundedSetting for ReuseWindowBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 5 * 60;
    const SETTING: AuthSetting = AuthSetting::ReuseWindow;
}

#[cfg(feature = "jwt")]
impl DurationSetting for ReuseWindowBounds {}

/// A value of [`ReuseWindowBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::ReuseWindow = aster_forge_auth::ReuseWindow::secs::<301>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::ReuseWindow = aster_forge_auth::ReuseWindow::secs::<0>();
/// ```
#[cfg(feature = "jwt")]
pub type ReuseWindow = Bounded<ReuseWindowBounds>;

/// The refresh requests one instance runs or queues at once: 1 to 65 536.
#[cfg(feature = "jwt")]
#[derive(Debug)]
pub enum RefreshConcurrencyBounds {}

#[cfg(feature = "jwt")]
impl sealed::Sealed for RefreshConcurrencyBounds {}

#[cfg(feature = "jwt")]
impl BoundedSetting for RefreshConcurrencyBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 64 * 1024;
    const SETTING: AuthSetting = AuthSetting::RefreshConcurrency;
}

#[cfg(feature = "jwt")]
impl CountSetting for RefreshConcurrencyBounds {}

/// A value of [`RefreshConcurrencyBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::RefreshConcurrency = aster_forge_auth::RefreshConcurrency::new::<65537>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::RefreshConcurrency = aster_forge_auth::RefreshConcurrency::new::<0>();
/// ```
#[cfg(feature = "jwt")]
pub type RefreshConcurrency = Bounded<RefreshConcurrencyBounds>;

/// The memory-hard password hash jobs one instance runs at once: 1 to 64.
#[cfg(feature = "password")]
#[derive(Debug)]
pub enum PasswordHashConcurrencyBounds {}

#[cfg(feature = "password")]
impl sealed::Sealed for PasswordHashConcurrencyBounds {}

#[cfg(feature = "password")]
impl BoundedSetting for PasswordHashConcurrencyBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 64;
    const SETTING: AuthSetting = AuthSetting::PasswordHashConcurrency;
}

#[cfg(feature = "password")]
impl CountSetting for PasswordHashConcurrencyBounds {}

/// A value of [`PasswordHashConcurrencyBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::PasswordHashConcurrency = aster_forge_auth::PasswordHashConcurrency::new::<65>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::PasswordHashConcurrency = aster_forge_auth::PasswordHashConcurrency::new::<0>();
/// ```
#[cfg(feature = "password")]
pub type PasswordHashConcurrency = Bounded<PasswordHashConcurrencyBounds>;

/// The failures inside a login backoff window that start the first backoff: 1 to 16.
#[cfg(feature = "login-backoff")]
#[derive(Debug)]
pub enum BackoffThresholdBounds {}

#[cfg(feature = "login-backoff")]
impl sealed::Sealed for BackoffThresholdBounds {}

#[cfg(feature = "login-backoff")]
impl BoundedSetting for BackoffThresholdBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 16;
    const SETTING: AuthSetting = AuthSetting::BackoffThreshold;
}

#[cfg(feature = "login-backoff")]
impl CountSetting for BackoffThresholdBounds {}

/// A value of [`BackoffThresholdBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::BackoffThreshold = aster_forge_auth::BackoffThreshold::new::<17>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::BackoffThreshold = aster_forge_auth::BackoffThreshold::new::<0>();
/// ```
#[cfg(feature = "login-backoff")]
pub type BackoffThreshold = Bounded<BackoffThresholdBounds>;

/// A login backoff window or delay: 1 second to 30 days. Both become cache lifetimes, which every
/// cache backend represents in this range.
#[cfg(feature = "login-backoff")]
#[derive(Debug)]
pub enum BackoffSecondsBounds {}

#[cfg(feature = "login-backoff")]
impl sealed::Sealed for BackoffSecondsBounds {}

#[cfg(feature = "login-backoff")]
impl BoundedSetting for BackoffSecondsBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 30 * 24 * 60 * 60;
    const SETTING: AuthSetting = AuthSetting::BackoffSeconds;
}

#[cfg(feature = "login-backoff")]
impl DurationSetting for BackoffSecondsBounds {}

/// A value of [`BackoffSecondsBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::BackoffSeconds = aster_forge_auth::BackoffSeconds::secs::<2592001>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::BackoffSeconds = aster_forge_auth::BackoffSeconds::secs::<0>();
/// ```
#[cfg(feature = "login-backoff")]
pub type BackoffSeconds = Bounded<BackoffSecondsBounds>;

/// The longest identifier or password a credential check reads: 1 byte to 64 KiB.
#[cfg(feature = "credentials")]
#[derive(Debug)]
pub enum InputBytesBounds {}

#[cfg(feature = "credentials")]
impl sealed::Sealed for InputBytesBounds {}

#[cfg(feature = "credentials")]
impl BoundedSetting for InputBytesBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 64 * 1024;
    const SETTING: AuthSetting = AuthSetting::InputBytes;
}

#[cfg(feature = "credentials")]
impl CountSetting for InputBytesBounds {}

/// A value of [`InputBytesBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::InputBytes = aster_forge_auth::InputBytes::new::<65537>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::InputBytes = aster_forge_auth::InputBytes::new::<0>();
/// ```
#[cfg(feature = "credentials")]
pub type InputBytes = Bounded<InputBytesBounds>;

/// A verification link's or code's lifetime: 1 second to 30 days.
#[cfg(feature = "verification")]
#[derive(Debug)]
pub enum TokenTtlBounds {}

#[cfg(feature = "verification")]
impl sealed::Sealed for TokenTtlBounds {}

#[cfg(feature = "verification")]
impl BoundedSetting for TokenTtlBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 30 * 24 * 60 * 60;
    const SETTING: AuthSetting = AuthSetting::VerificationTokenTtl;
}

#[cfg(feature = "verification")]
impl DurationSetting for TokenTtlBounds {}

/// A value of [`TokenTtlBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::verification::TokenTtl = aster_forge_auth::verification::TokenTtl::secs::<2592001>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::verification::TokenTtl = aster_forge_auth::verification::TokenTtl::secs::<0>();
/// ```
#[cfg(feature = "verification")]
pub type TokenTtl = Bounded<TokenTtlBounds>;

/// How long a started cooldown refuses the next start: 1 second to 1 day.
#[cfg(feature = "verification")]
#[derive(Debug)]
pub enum CooldownPeriodBounds {}

#[cfg(feature = "verification")]
impl sealed::Sealed for CooldownPeriodBounds {}

#[cfg(feature = "verification")]
impl BoundedSetting for CooldownPeriodBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 24 * 60 * 60;
    const SETTING: AuthSetting = AuthSetting::CooldownPeriod;
}

#[cfg(feature = "verification")]
impl DurationSetting for CooldownPeriodBounds {}

/// A value of [`CooldownPeriodBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::verification::CooldownPeriod = aster_forge_auth::verification::CooldownPeriod::secs::<86401>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::verification::CooldownPeriod = aster_forge_auth::verification::CooldownPeriod::secs::<0>();
/// ```
#[cfg(feature = "verification")]
pub type CooldownPeriod = Bounded<CooldownPeriodBounds>;

/// The decimal digits of a verification code: 6 to 10.
#[cfg(feature = "verification")]
#[derive(Debug)]
pub enum CodeDigitsBounds {}

#[cfg(feature = "verification")]
impl sealed::Sealed for CodeDigitsBounds {}

#[cfg(feature = "verification")]
impl BoundedSetting for CodeDigitsBounds {
    const MIN: u32 = 6;
    const MAX: u32 = 10;
    const SETTING: AuthSetting = AuthSetting::CodeDigits;
}

#[cfg(feature = "verification")]
impl CountSetting for CodeDigitsBounds {}

/// A value of [`CodeDigitsBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::verification::CodeDigits = aster_forge_auth::verification::CodeDigits::new::<11>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::verification::CodeDigits = aster_forge_auth::verification::CodeDigits::new::<5>();
/// ```
#[cfg(feature = "verification")]
pub type CodeDigits = Bounded<CodeDigitsBounds>;

/// The attempts a verification code allows: 1 to 20.
#[cfg(feature = "verification")]
#[derive(Debug)]
pub enum CodeAttemptsBounds {}

#[cfg(feature = "verification")]
impl sealed::Sealed for CodeAttemptsBounds {}

#[cfg(feature = "verification")]
impl BoundedSetting for CodeAttemptsBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 20;
    const SETTING: AuthSetting = AuthSetting::CodeAttempts;
}

#[cfg(feature = "verification")]
impl CountSetting for CodeAttemptsBounds {}

/// A value of [`CodeAttemptsBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::verification::CodeAttempts = aster_forge_auth::verification::CodeAttempts::new::<21>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::verification::CodeAttempts = aster_forge_auth::verification::CodeAttempts::new::<0>();
/// ```
#[cfg(feature = "verification")]
pub type CodeAttempts = Bounded<CodeAttemptsBounds>;

/// The recovery codes one replacement issues: 1 to 32.
#[cfg(feature = "mfa")]
#[derive(Debug)]
pub enum RecoveryCodeCountBounds {}

#[cfg(feature = "mfa")]
impl sealed::Sealed for RecoveryCodeCountBounds {}

#[cfg(feature = "mfa")]
impl BoundedSetting for RecoveryCodeCountBounds {
    const MIN: u32 = 1;
    const MAX: u32 = 32;
    const SETTING: AuthSetting = AuthSetting::RecoveryCodeCount;
}

#[cfg(feature = "mfa")]
impl CountSetting for RecoveryCodeCountBounds {}

/// A value of [`RecoveryCodeCountBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::mfa::RecoveryCodeCount = aster_forge_auth::mfa::RecoveryCodeCount::new::<33>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::mfa::RecoveryCodeCount = aster_forge_auth::mfa::RecoveryCodeCount::new::<0>();
/// ```
#[cfg(feature = "mfa")]
pub type RecoveryCodeCount = Bounded<RecoveryCodeCountBounds>;

#[cfg(test)]
mod tests;
