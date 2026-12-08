//! The generic bounded setting: one implementation, checked through the settings of every
//! feature this build has.

use super::*;

/// A test-only setting with a narrow range, so every edge is a literal.
enum Narrow {}
impl sealed::Sealed for Narrow {}
impl BoundedSetting for Narrow {
    const MIN: u32 = 3;
    const MAX: u32 = 7;
    const SETTING: AuthSetting = AuthSetting::BackoffThreshold;
}
impl CountSetting for Narrow {}

type NarrowValue = Bounded<Narrow>;

fn refused(problem: SettingProblem) -> SettingError {
    SettingError {
        setting: AuthSetting::BackoffThreshold,
        problem,
    }
}

const OUT_OF_RANGE: SettingProblem = SettingProblem::OutOfRange { min: 3, max: 7 };

#[test]
fn every_conversion_accepts_the_range_and_refuses_the_rest() {
    for value in [3, 4, 7] {
        assert_eq!(NarrowValue::try_from(value).map(Bounded::get), Ok(value));
        assert_eq!(
            value.to_string().parse::<NarrowValue>().map(Bounded::get),
            Ok(value)
        );
        assert_eq!(
            serde_json::from_str::<NarrowValue>(&value.to_string())
                .map(Bounded::get)
                .ok(),
            Some(value)
        );
    }
    for value in [0, 2, 8, u32::MAX] {
        assert_eq!(
            NarrowValue::try_from(value),
            Err(refused(OUT_OF_RANGE)),
            "{value}"
        );
        assert_eq!(
            value.to_string().parse::<NarrowValue>(),
            Err(refused(OUT_OF_RANGE)),
            "{value}"
        );
        let error = serde_json::from_str::<NarrowValue>(&value.to_string()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "login backoff threshold must be between 3 and 7",
            "{value}"
        );
    }
}

#[test]
fn stored_text_is_a_whole_number_around_whitespace() {
    assert_eq!(" 5\n".parse::<NarrowValue>().map(Bounded::get), Ok(5));
    for text in ["", "five", "5.0", "-5", "+", "4294967296", "0x5"] {
        assert_eq!(
            text.parse::<NarrowValue>(),
            Err(refused(SettingProblem::NotANumber)),
            "{text:?}"
        );
    }
    assert!(serde_json::from_str::<NarrowValue>("\"5\"").is_err());
    assert!(serde_json::from_str::<NarrowValue>("-1").is_err());
}

#[test]
fn a_value_round_trips_through_display_and_serde() {
    let value = NarrowValue::new::<6>();
    assert_eq!(value.to_string(), "6");
    assert_eq!(value.to_string().parse::<NarrowValue>(), Ok(value));
    assert_eq!(serde_json::to_string(&value).unwrap(), "6");
    assert_eq!(u32::from(value), 6);
    assert_eq!(
        format!("{value:?}"),
        "Bounded(BackoffThreshold, 6)",
        "Debug names the setting"
    );
}

#[test]
fn values_compare_by_number() {
    let (low, high) = (NarrowValue::new::<3>(), NarrowValue::new::<7>());
    assert!(low < high);
    assert_eq!(low.max(high), high);
    assert_ne!(low, high);
}

#[test]
fn the_error_names_the_setting_and_the_range() {
    let error = refused(OUT_OF_RANGE);
    assert_eq!(error.setting(), AuthSetting::BackoffThreshold);
    assert_eq!(error.problem(), OUT_OF_RANGE);
    assert_eq!(
        refused(SettingProblem::NotANumber).to_string(),
        "login backoff threshold must be a whole number"
    );
}

/// One setting's range, after checking that both ends convert and the values next to them do
/// not.
#[cfg(any(
    feature = "jwt",
    feature = "password",
    feature = "login-backoff",
    feature = "credentials",
    feature = "verification",
    feature = "mfa"
))]
fn range<S: BoundedSetting>() -> (u32, u32, AuthSetting) {
    assert_eq!(Bounded::<S>::try_from(S::MIN).map(u32::from), Ok(S::MIN));
    assert_eq!(Bounded::<S>::try_from(S::MAX).map(u32::from), Ok(S::MAX));
    if let Some(below) = S::MIN.checked_sub(1) {
        assert!(Bounded::<S>::try_from(below).is_err());
    }
    assert!(Bounded::<S>::try_from(S::MAX + 1).is_err());
    (S::MIN, S::MAX, S::SETTING)
}

/// One day in seconds.
#[cfg(any(feature = "jwt", feature = "login-backoff", feature = "verification"))]
const DAY: u32 = 24 * 60 * 60;

#[cfg(feature = "jwt")]
#[test]
fn jwt_settings_have_their_documented_ranges() {
    use AuthSetting as A;
    assert_eq!(range::<TokenLifetimeBounds>(), (1, 365 * DAY, A::TokenLifetime));
    assert_eq!(range::<JwtLeewayBounds>(), (0, 300, A::JwtLeeway));
    assert_eq!(range::<TokenBytesBounds>(), (1024, 65_536, A::TokenBytes));
    assert_eq!(range::<ReuseWindowBounds>(), (1, 300, A::ReuseWindow));
    assert_eq!(
        range::<RefreshConcurrencyBounds>(),
        (1, 65_536, A::RefreshConcurrency)
    );
}

#[cfg(feature = "password")]
#[test]
fn password_settings_have_their_documented_ranges() {
    assert_eq!(
        range::<PasswordHashConcurrencyBounds>(),
        (1, 64, AuthSetting::PasswordHashConcurrency)
    );
}

#[cfg(feature = "login-backoff")]
#[test]
fn backoff_settings_have_their_documented_ranges() {
    assert_eq!(
        range::<BackoffThresholdBounds>(),
        (1, 16, AuthSetting::BackoffThreshold)
    );
    assert_eq!(
        range::<BackoffSecondsBounds>(),
        (1, 30 * DAY, AuthSetting::BackoffSeconds)
    );
}

#[cfg(feature = "credentials")]
#[test]
fn credential_settings_have_their_documented_ranges() {
    assert_eq!(
        range::<InputBytesBounds>(),
        (1, 65_536, AuthSetting::InputBytes)
    );
}

#[cfg(feature = "verification")]
#[test]
fn verification_settings_have_their_documented_ranges() {
    use AuthSetting as A;
    assert_eq!(range::<TokenTtlBounds>(), (1, 30 * DAY, A::VerificationTokenTtl));
    assert_eq!(range::<CooldownPeriodBounds>(), (1, DAY, A::CooldownPeriod));
    assert_eq!(range::<CodeDigitsBounds>(), (6, 10, A::CodeDigits));
    assert_eq!(range::<CodeAttemptsBounds>(), (1, 20, A::CodeAttempts));
}

#[cfg(feature = "mfa")]
#[test]
fn mfa_settings_have_their_documented_ranges() {
    assert_eq!(
        range::<RecoveryCodeCountBounds>(),
        (1, 32, AuthSetting::RecoveryCodeCount)
    );
}

/// The longest token lifetime added to the latest time the clock can read stays representable:
/// issuing cannot overflow on a lifetime that parsed.
#[cfg(feature = "jwt")]
#[test]
fn the_longest_token_lifetime_never_overflows_an_expiry() {
    let latest = chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp();
    assert!(
        latest
            .checked_add(i64::from(TokenLifetimeBounds::MAX))
            .is_some()
    );
}

#[cfg(feature = "jwt")]
#[test]
fn durations_read_as_seconds_and_as_a_duration() {
    let lifetime = TokenLifetime::secs::<900>();
    assert_eq!(lifetime.as_secs(), 900);
    assert_eq!(lifetime.as_duration(), Duration::from_secs(900));
}
