//! The bounded settings of the auth crate: the durations and counts its APIs take from product
//! configuration, and their ranges.
//!
//! Each setting is an [`aster_forge_utils::setting::Bounded`] value of a marker type here, the
//! same type products use for their own bounded settings: a constant out of range does not
//! compile, and a configured value is refused where it is parsed, with a
//! [`SettingError`](aster_forge_utils::setting::SettingError) that names the setting.
//! [`SettingError::is_for`](aster_forge_utils::setting::SettingError::is_for) says which one.

#[cfg(feature = "accounts")]
use aster_forge_utils::setting::DurationBounds;
#[cfg(feature = "password")]
use aster_forge_utils::setting::{Bounded, Bounds, CountBounds};

// The settings. Each marker is uninhabited: it only names a setting and its range.

/// An access or refresh token's lifetime: 1 second to 365 days. A token issued at any time the
/// clock can read expires at a representable time, so issuing never fails on the lifetime.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum TokenLifetimeBounds {}

#[cfg(feature = "accounts")]
impl Bounds for TokenLifetimeBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 365 * 24 * 60 * 60;
    const NAME: &'static str = "token lifetime (seconds)";
}

#[cfg(feature = "accounts")]
impl DurationBounds for TokenLifetimeBounds {}

/// A value of [`TokenLifetimeBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::tokens::TokenLifetime = aster_forge_auth::tokens::TokenLifetime::secs::<31536001>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::tokens::TokenLifetime = aster_forge_auth::tokens::TokenLifetime::secs::<0>();
/// ```
#[cfg(feature = "accounts")]
pub type TokenLifetime = Bounded<TokenLifetimeBounds>;

/// The clock skew a JWT verifier accepts: 0 to 300 seconds.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum JwtLeewayBounds {}

#[cfg(feature = "accounts")]
impl Bounds for JwtLeewayBounds {
    const MIN: u64 = 0;
    const MAX: u64 = 5 * 60;
    const NAME: &'static str = "JWT leeway (seconds)";
}

#[cfg(feature = "accounts")]
impl DurationBounds for JwtLeewayBounds {}

/// A value of [`JwtLeewayBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::tokens::JwtLeeway = aster_forge_auth::tokens::JwtLeeway::secs::<301>();
/// ```
#[cfg(feature = "accounts")]
pub type JwtLeeway = Bounded<JwtLeewayBounds>;

/// The largest JWT a signer issues or a verifier parses: 1 KiB to 64 KiB.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum TokenBytesBounds {}

#[cfg(feature = "accounts")]
impl Bounds for TokenBytesBounds {
    const MIN: u64 = 1024;
    const MAX: u64 = 64 * 1024;
    const NAME: &'static str = "JWT size (bytes)";
}

#[cfg(feature = "accounts")]
impl CountBounds for TokenBytesBounds {}

/// A value of [`TokenBytesBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::tokens::TokenBytes = aster_forge_auth::tokens::TokenBytes::new::<65537>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::tokens::TokenBytes = aster_forge_auth::tokens::TokenBytes::new::<1023>();
/// ```
#[cfg(feature = "accounts")]
pub type TokenBytes = Bounded<TokenBytesBounds>;

/// The live bearer sessions (launchers) one account keeps: 1 to 100. Issuing one more revokes
/// the oldest beyond it.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum BearerSessionsBounds {}

#[cfg(feature = "accounts")]
impl Bounds for BearerSessionsBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 100;
    const NAME: &'static str = "live bearer sessions per account";
}

#[cfg(feature = "accounts")]
impl CountBounds for BearerSessionsBounds {}

/// A value of [`BearerSessionsBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::sessions::BearerSessions = aster_forge_auth::sessions::BearerSessions::new::<101>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::sessions::BearerSessions = aster_forge_auth::sessions::BearerSessions::new::<0>();
/// ```
#[cfg(feature = "accounts")]
pub type BearerSessions = Bounded<BearerSessionsBounds>;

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
/// const TOO_LARGE: aster_forge_auth::credentials::PasswordHashConcurrency = aster_forge_auth::credentials::PasswordHashConcurrency::new::<65>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::credentials::PasswordHashConcurrency = aster_forge_auth::credentials::PasswordHashConcurrency::new::<0>();
/// ```
#[cfg(feature = "password")]
pub type PasswordHashConcurrency = Bounded<PasswordHashConcurrencyBounds>;

/// The failures inside a login backoff window that start the first backoff: 1 to 16.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum BackoffThresholdBounds {}

#[cfg(feature = "accounts")]
impl Bounds for BackoffThresholdBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 16;
    const NAME: &'static str = "login backoff threshold";
}

#[cfg(feature = "accounts")]
impl CountBounds for BackoffThresholdBounds {}

/// A value of [`BackoffThresholdBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::credentials::BackoffThreshold = aster_forge_auth::credentials::BackoffThreshold::new::<17>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::credentials::BackoffThreshold = aster_forge_auth::credentials::BackoffThreshold::new::<0>();
/// ```
#[cfg(feature = "accounts")]
pub type BackoffThreshold = Bounded<BackoffThresholdBounds>;

/// A login backoff window or delay: 1 second to 30 days. Both become cache lifetimes, which every
/// cache backend represents in this range.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum BackoffSecondsBounds {}

#[cfg(feature = "accounts")]
impl Bounds for BackoffSecondsBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 30 * 24 * 60 * 60;
    const NAME: &'static str = "login backoff window or delay (seconds)";
}

#[cfg(feature = "accounts")]
impl DurationBounds for BackoffSecondsBounds {}

/// A value of [`BackoffSecondsBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::credentials::BackoffSeconds = aster_forge_auth::credentials::BackoffSeconds::secs::<2592001>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::credentials::BackoffSeconds = aster_forge_auth::credentials::BackoffSeconds::secs::<0>();
/// ```
#[cfg(feature = "accounts")]
pub type BackoffSeconds = Bounded<BackoffSecondsBounds>;

/// The longest identifier or password a credential check reads: 1 byte to 64 KiB.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum InputBytesBounds {}

#[cfg(feature = "accounts")]
impl Bounds for InputBytesBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 64 * 1024;
    const NAME: &'static str = "credential input size (bytes)";
}

#[cfg(feature = "accounts")]
impl CountBounds for InputBytesBounds {}

/// A value of [`InputBytesBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::credentials::InputBytes = aster_forge_auth::credentials::InputBytes::new::<65537>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::credentials::InputBytes = aster_forge_auth::credentials::InputBytes::new::<0>();
/// ```
#[cfg(feature = "accounts")]
pub type InputBytes = Bounded<InputBytesBounds>;

/// How long a registration waits for its activation (feature `accounts`): a username a
/// registration with a taken address tried is held as long, and an account still awaiting
/// activation is kept as long. One value for both, so a taken address and a free one look the
/// same throughout. 10 minutes to 30 days. Part of the flows' policy, so a configuration reload
/// changes it for the next registration; a registration already made keeps the end it was given.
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
/// const TOO_SHORT: aster_forge_auth::flows::RegistrationWindow = aster_forge_auth::flows::RegistrationWindow::secs::<599>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_LONG: aster_forge_auth::flows::RegistrationWindow = aster_forge_auth::flows::RegistrationWindow::secs::<2592001>();
/// ```
#[cfg(feature = "accounts")]
pub type RegistrationWindow = Bounded<RegistrationWindowBounds>;

/// A verification link's or code's lifetime: 1 second to 30 days.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum TokenTtlBounds {}

#[cfg(feature = "accounts")]
impl Bounds for TokenTtlBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 30 * 24 * 60 * 60;
    const NAME: &'static str = "verification token lifetime (seconds)";
}

#[cfg(feature = "accounts")]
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
#[cfg(feature = "accounts")]
pub type TokenTtl = Bounded<TokenTtlBounds>;

/// How long a started cooldown refuses the next start: 1 second to 1 day.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum CooldownPeriodBounds {}

#[cfg(feature = "accounts")]
impl Bounds for CooldownPeriodBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 24 * 60 * 60;
    const NAME: &'static str = "cooldown period (seconds)";
}

#[cfg(feature = "accounts")]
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
#[cfg(feature = "accounts")]
pub type CooldownPeriod = Bounded<CooldownPeriodBounds>;

/// How long one account flow delivery may take, its retries included: 1 to 60 seconds.
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum DeliveryDeadlineBounds {}

#[cfg(feature = "accounts")]
impl Bounds for DeliveryDeadlineBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 60;
    const NAME: &'static str = "delivery deadline (seconds)";
}

#[cfg(feature = "accounts")]
impl DurationBounds for DeliveryDeadlineBounds {}

/// A value of [`DeliveryDeadlineBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LONG: aster_forge_auth::flows::DeliveryDeadline = aster_forge_auth::flows::DeliveryDeadline::secs::<61>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SHORT: aster_forge_auth::flows::DeliveryDeadline = aster_forge_auth::flows::DeliveryDeadline::secs::<0>();
/// ```
#[cfg(feature = "accounts")]
pub type DeliveryDeadline = Bounded<DeliveryDeadlineBounds>;

/// How many takes an allowance window admits per period: 1 to 16 (each is a stored slot).
#[cfg(feature = "accounts")]
#[derive(Debug)]
pub enum AllowanceCountBounds {}

#[cfg(feature = "accounts")]
impl Bounds for AllowanceCountBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 16;
    const NAME: &'static str = "allowance count";
}

#[cfg(feature = "accounts")]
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
#[cfg(feature = "accounts")]
pub type AllowanceCount = Bounded<AllowanceCountBounds>;

/// The decimal digits of a verification code (feature `mfa`, the email codes): 6 to 10.
#[cfg(feature = "mfa")]
#[derive(Debug)]
pub enum CodeDigitsBounds {}

#[cfg(feature = "mfa")]
impl Bounds for CodeDigitsBounds {
    const MIN: u64 = 6;
    const MAX: u64 = 10;
    const NAME: &'static str = "verification code digits";
}

#[cfg(feature = "mfa")]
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
#[cfg(feature = "mfa")]
pub type CodeDigits = Bounded<CodeDigitsBounds>;

/// The attempts a verification code allows (feature `mfa`, the email codes): 1 to 20.
#[cfg(feature = "mfa")]
#[derive(Debug)]
pub enum CodeAttemptsBounds {}

#[cfg(feature = "mfa")]
impl Bounds for CodeAttemptsBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 20;
    const NAME: &'static str = "verification code attempts";
}

#[cfg(feature = "mfa")]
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
#[cfg(feature = "mfa")]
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

/// A CAPTCHA challenge's lifetime: 1 second to 1 hour.
#[cfg(feature = "captcha")]
#[derive(Debug)]
pub enum CaptchaTtlBounds {}

#[cfg(feature = "captcha")]
impl Bounds for CaptchaTtlBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 3600;
    const NAME: &'static str = "captcha lifetime (seconds)";
}

#[cfg(feature = "captcha")]
impl DurationBounds for CaptchaTtlBounds {}

/// A value of [`CaptchaTtlBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::captcha::CaptchaTtl = aster_forge_auth::captcha::CaptchaTtl::secs::<3601>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::captcha::CaptchaTtl = aster_forge_auth::captcha::CaptchaTtl::secs::<0>();
/// ```
#[cfg(feature = "captcha")]
pub type CaptchaTtl = Bounded<CaptchaTtlBounds>;

/// The answers one CAPTCHA challenge accepts: 1 to 10.
#[cfg(feature = "captcha")]
#[derive(Debug)]
pub enum CaptchaMaxAttemptsBounds {}

#[cfg(feature = "captcha")]
impl Bounds for CaptchaMaxAttemptsBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 10;
    const NAME: &'static str = "captcha answer attempts";
}

#[cfg(feature = "captcha")]
impl CountBounds for CaptchaMaxAttemptsBounds {}

/// A value of [`CaptchaMaxAttemptsBounds`]. A constant out of range does not compile:
///
/// ```compile_fail,E0080
/// const TOO_LARGE: aster_forge_auth::captcha::CaptchaMaxAttempts = aster_forge_auth::captcha::CaptchaMaxAttempts::new::<11>();
/// ```
///
/// ```compile_fail,E0080
/// const TOO_SMALL: aster_forge_auth::captcha::CaptchaMaxAttempts = aster_forge_auth::captcha::CaptchaMaxAttempts::new::<0>();
/// ```
#[cfg(feature = "captcha")]
pub type CaptchaMaxAttempts = Bounded<CaptchaMaxAttemptsBounds>;

#[cfg(test)]
mod tests;
