//! The auth crate's settings: each has its documented range and name. The shared type itself is
//! tested in `aster_forge_utils::setting`.

#[cfg(any(
    feature = "tokens",
    feature = "password",
    feature = "credentials",
    feature = "credentials",
    feature = "verification",
    feature = "mfa"
))]
use super::*;

/// One setting's range, after checking that both ends convert and the values next to them do
/// not.
#[cfg(any(
    feature = "tokens",
    feature = "password",
    feature = "credentials",
    feature = "credentials",
    feature = "verification",
    feature = "mfa"
))]
fn range<S: Bounds>() -> (u64, u64, &'static str) {
    assert_eq!(Bounded::<S>::try_from(S::MIN).map(u64::from), Ok(S::MIN));
    assert_eq!(Bounded::<S>::try_from(S::MAX).map(u64::from), Ok(S::MAX));
    if let Some(below) = S::MIN.checked_sub(1) {
        assert!(Bounded::<S>::try_from(below).is_err());
    }
    if let Some(above) = S::MAX.checked_add(1) {
        let error = Bounded::<S>::try_from(above).unwrap_err();
        assert!(error.is_for::<Bounded<S>>());
    }
    (S::MIN, S::MAX, S::NAME)
}

/// One day in seconds.
#[cfg(any(feature = "tokens", feature = "credentials", feature = "verification"))]
const DAY: u64 = 24 * 60 * 60;

#[cfg(feature = "tokens")]
#[test]
fn jwt_settings_have_their_documented_ranges() {
    assert_eq!(
        range::<TokenLifetimeBounds>(),
        (1, 365 * DAY, "token lifetime (seconds)")
    );
    assert_eq!(range::<JwtLeewayBounds>(), (0, 300, "JWT leeway (seconds)"));
    assert_eq!(
        range::<TokenBytesBounds>(),
        (1024, 65_536, "JWT size (bytes)")
    );
}

#[cfg(feature = "password")]
#[test]
fn password_settings_have_their_documented_ranges() {
    assert_eq!(
        range::<PasswordHashConcurrencyBounds>(),
        (1, 64, "password hash concurrency")
    );
}

#[cfg(feature = "credentials")]
#[test]
fn backoff_settings_have_their_documented_ranges() {
    assert_eq!(
        range::<BackoffThresholdBounds>(),
        (1, 16, "login backoff threshold")
    );
    assert_eq!(
        range::<BackoffSecondsBounds>(),
        (1, 30 * DAY, "login backoff window or delay (seconds)")
    );
}

#[cfg(feature = "credentials")]
#[test]
fn credential_settings_have_their_documented_ranges() {
    assert_eq!(
        range::<InputBytesBounds>(),
        (1, 65_536, "credential input size (bytes)")
    );
}

#[cfg(feature = "flows")]
#[test]
fn the_delivery_deadline_has_its_documented_range() {
    assert_eq!(
        range::<DeliveryDeadlineBounds>(),
        (1, 60, "delivery deadline (seconds)")
    );
}

#[cfg(feature = "flows")]
#[test]
fn the_registration_window_has_its_documented_range() {
    assert_eq!(
        range::<RegistrationWindowBounds>(),
        (10 * 60, 30 * DAY, "registration window (seconds)")
    );
}

#[cfg(feature = "verification")]
#[test]
fn verification_settings_have_their_documented_ranges() {
    assert_eq!(
        range::<TokenTtlBounds>(),
        (1, 30 * DAY, "verification token lifetime (seconds)")
    );
    assert_eq!(
        range::<CooldownPeriodBounds>(),
        (1, DAY, "cooldown period (seconds)")
    );
    assert_eq!(range::<AllowanceCountBounds>(), (1, 16, "allowance count"));
    assert_eq!(
        range::<CodeDigitsBounds>(),
        (6, 10, "verification code digits")
    );
    assert_eq!(
        range::<CodeAttemptsBounds>(),
        (1, 20, "verification code attempts")
    );
}

#[cfg(feature = "mfa")]
#[test]
fn mfa_settings_have_their_documented_ranges() {
    assert_eq!(
        range::<RecoveryCodeCountBounds>(),
        (1, 32, "recovery code count")
    );
}

/// The longest token lifetime added to the latest time the clock can read stays representable:
/// issuing cannot overflow on a lifetime that parsed.
#[cfg(feature = "tokens")]
#[test]
fn the_longest_token_lifetime_never_overflows_an_expiry() {
    let latest = chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp();
    assert!(
        latest
            .checked_add(i64::try_from(TokenLifetimeBounds::MAX).unwrap())
            .is_some()
    );
}

#[cfg(feature = "accounts")]
#[test]
fn bearer_session_cap_has_its_documented_range() {
    assert_eq!(
        range::<BearerSessionsBounds>(),
        (1, 100, "live bearer sessions per account")
    );
}
