//! The bounded settings of the auth crate: the durations and counts its APIs take from product
//! configuration, and their ranges.
//!
//! Each setting is an [`aster_forge_utils::setting::Bounded`] value of a marker type here, the
//! same type products use for their own bounded settings: a constant out of range does not
//! compile, and a configured value is refused where it is parsed, with a
//! [`SettingError`](aster_forge_utils::setting::SettingError) that names the setting.
//! [`SettingError::is_for`](aster_forge_utils::setting::SettingError::is_for) says which one.

#[cfg(any(feature = "jwt", feature = "login-backoff", feature = "verification"))]
use aster_forge_utils::setting::DurationBounds;
#[cfg(any(
    feature = "jwt",
    feature = "password",
    feature = "login-backoff",
    feature = "credentials",
    feature = "verification",
    feature = "mfa"
))]
use aster_forge_utils::setting::{Bounded, Bounds, CountBounds};

// The settings. Each marker is uninhabited: it only names a setting and its range.

/// An access or refresh token's lifetime: 1 second to 365 days. A token issued at any time the
/// clock can read expires at a representable time, so issuing never fails on the lifetime.
#[cfg(feature = "jwt")]
#[derive(Debug)]
pub enum TokenLifetimeBounds {}

#[cfg(feature = "jwt")]
impl Bounds for TokenLifetimeBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 365 * 24 * 60 * 60;
    const NAME: &'static str = "token lifetime (seconds)";
}

#[cfg(feature = "jwt")]
impl DurationBounds for TokenLifetimeBounds {}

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
impl Bounds for JwtLeewayBounds {
    const MIN: u64 = 0;
    const MAX: u64 = 5 * 60;
    const NAME: &'static str = "JWT leeway (seconds)";
}

#[cfg(feature = "jwt")]
impl DurationBounds for JwtLeewayBounds {}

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
impl Bounds for TokenBytesBounds {
    const MIN: u64 = 1024;
    const MAX: u64 = 64 * 1024;
    const NAME: &'static str = "JWT size (bytes)";
}

#[cfg(feature = "jwt")]
impl CountBounds for TokenBytesBounds {}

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
impl Bounds for ReuseWindowBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 5 * 60;
    const NAME: &'static str = "refresh reuse window (seconds)";
}

#[cfg(feature = "jwt")]
impl DurationBounds for ReuseWindowBounds {}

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
impl Bounds for RefreshConcurrencyBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 64 * 1024;
    const NAME: &'static str = "refresh concurrency";
}

#[cfg(feature = "jwt")]
impl CountBounds for RefreshConcurrencyBounds {}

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
impl Bounds for PasswordHashConcurrencyBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 64;
    const NAME: &'static str = "password hash concurrency";
}

#[cfg(feature = "password")]
impl CountBounds for PasswordHashConcurrencyBounds {}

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
impl Bounds for BackoffThresholdBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 16;
    const NAME: &'static str = "login backoff threshold";
}

#[cfg(feature = "login-backoff")]
impl CountBounds for BackoffThresholdBounds {}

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
impl Bounds for BackoffSecondsBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 30 * 24 * 60 * 60;
    const NAME: &'static str = "login backoff window or delay (seconds)";
}

#[cfg(feature = "login-backoff")]
impl DurationBounds for BackoffSecondsBounds {}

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
impl Bounds for InputBytesBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 64 * 1024;
    const NAME: &'static str = "credential input size (bytes)";
}

#[cfg(feature = "credentials")]
impl CountBounds for InputBytesBounds {}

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

/// How long a registration waits for its activation (feature `accounts`): a username a
/// registration with a taken address tried is held as long, and an account still awaiting
/// activation is kept as long. One value for both, so a taken address and a free one look the
/// same throughout. 10 minutes to 30 days.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum RegistrationWindowBounds {}

#[cfg(feature = "accounts")]
impl Bounds for RegistrationWindowBounds {
    const MIN: u64 = 10 * 60;
    const MAX: u64 = 30 * 24 * 60 * 60;
    const NAME: &'static str = "registration window (seconds)";
}

#[cfg(feature = "accounts")]
impl DurationBounds for RegistrationWindowBounds {}

/// A value of [`RegistrationWindowBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_SHORT: aster_forge_auth::accounts::RegistrationWindow = aster_forge_auth::accounts::RegistrationWindow::secs::<599>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_LONG: aster_forge_auth::accounts::RegistrationWindow = aster_forge_auth::accounts::RegistrationWindow::secs::<2592001>();
/// ```
#[cfg(feature = "accounts")]
pub type RegistrationWindow = Bounded<RegistrationWindowBounds>;

/// A verification link's or code's lifetime: 1 second to 30 days.
#[cfg(feature = "verification")]
#[derive(Debug)]
pub enum TokenTtlBounds {}

#[cfg(feature = "verification")]
impl Bounds for TokenTtlBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 30 * 24 * 60 * 60;
    const NAME: &'static str = "verification token lifetime (seconds)";
}

#[cfg(feature = "verification")]
impl DurationBounds for TokenTtlBounds {}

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
impl Bounds for CooldownPeriodBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 24 * 60 * 60;
    const NAME: &'static str = "cooldown period (seconds)";
}

#[cfg(feature = "verification")]
impl DurationBounds for CooldownPeriodBounds {}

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

/// How many takes an allowance window admits per period: 1 to 16 (each is a stored slot).
#[cfg(feature = "verification")]
#[derive(Debug)]
pub enum AllowanceCountBounds {}

#[cfg(feature = "verification")]
impl Bounds for AllowanceCountBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 16;
    const NAME: &'static str = "allowance count";
}

#[cfg(feature = "verification")]
impl CountBounds for AllowanceCountBounds {}

/// A value of [`AllowanceCountBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::verification::AllowanceCount = aster_forge_auth::verification::AllowanceCount::new::<17>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::verification::AllowanceCount = aster_forge_auth::verification::AllowanceCount::new::<0>();
/// ```
#[cfg(feature = "verification")]
pub type AllowanceCount = Bounded<AllowanceCountBounds>;

/// The decimal digits of a verification code: 6 to 10.
#[cfg(feature = "verification")]
#[derive(Debug)]
pub enum CodeDigitsBounds {}

#[cfg(feature = "verification")]
impl Bounds for CodeDigitsBounds {
    const MIN: u64 = 6;
    const MAX: u64 = 10;
    const NAME: &'static str = "verification code digits";
}

#[cfg(feature = "verification")]
impl CountBounds for CodeDigitsBounds {}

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
impl Bounds for CodeAttemptsBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 20;
    const NAME: &'static str = "verification code attempts";
}

#[cfg(feature = "verification")]
impl CountBounds for CodeAttemptsBounds {}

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
impl Bounds for RecoveryCodeCountBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 32;
    const NAME: &'static str = "recovery code count";
}

#[cfg(feature = "mfa")]
impl CountBounds for RecoveryCodeCountBounds {}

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
