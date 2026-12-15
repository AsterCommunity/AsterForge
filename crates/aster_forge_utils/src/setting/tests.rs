use super::*;

/// A test setting with a narrow range, so every edge is a literal.
enum Narrow {}
impl Bounds for Narrow {
    const MIN: u64 = 3;
    const MAX: u64 = 7;
    const NAME: &'static str = "narrow setting";
}
impl CountBounds for Narrow {}

type NarrowValue = Bounded<Narrow>;

/// A duration setting whose range fits a `u32` but not a `u16`.
enum Seconds {}
impl Bounds for Seconds {
    const MIN: u64 = 1;
    const MAX: u64 = 100_000;
    const NAME: &'static str = "test window (seconds)";
}
impl DurationBounds for Seconds {}

const OUT_OF_RANGE: SettingProblem = SettingProblem::OutOfRange { min: 3, max: 7 };

fn refused(problem: SettingProblem) -> SettingError {
    SettingError::of::<Narrow>(problem)
}

#[test]
fn every_conversion_accepts_the_range_and_refuses_the_rest() {
    for value in [3_u64, 4, 7] {
        assert_eq!(NarrowValue::try_from(value).map(u64::from), Ok(value));
        assert_eq!(
            value.to_string().parse::<NarrowValue>().map(u64::from),
            Ok(value)
        );
    }
    for value in [0, 2, 8, u64::MAX] {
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
    }
}

#[test]
fn stored_text_is_a_whole_number_around_whitespace() {
    assert_eq!(" 5\n".parse::<NarrowValue>().map(u64::from), Ok(5));
    // As `u64` reads it: a leading `+` and leading zeros are accepted.
    assert_eq!("+5".parse::<NarrowValue>().map(u64::from), Ok(5));
    assert_eq!("007".parse::<NarrowValue>().map(u64::from), Ok(7));
    for text in ["", "five", "5.0", "-5", "+", "18446744073709551616", "0x5"] {
        assert_eq!(
            text.parse::<NarrowValue>(),
            Err(refused(SettingProblem::NotANumber)),
            "{text:?}"
        );
    }
}

#[test]
fn a_value_round_trips_through_display_and_is_read_at_any_width_it_fits() {
    let value = NarrowValue::new::<6>();
    assert_eq!(value.to_string(), "6");
    assert_eq!(value.to_string().parse::<NarrowValue>(), Ok(value));
    assert_eq!(value.get::<u8>(), 6);
    assert_eq!(value.get::<i16>(), 6);
    assert_eq!(value.get::<usize>(), 6);
    assert_eq!(value.get::<u64>(), 6);
    assert_eq!(format!("{value:?}"), "Bounded(\"narrow setting\", 6)");

    let window = Bounded::<Seconds>::secs::<100_000>();
    assert_eq!(window.as_secs(), 100_000);
    assert_eq!(window.get::<u32>(), 100_000);
    assert_eq!(window.get::<i32>(), 100_000);
    let largest: Bounded<Positive> = u64::MAX.to_string().parse().unwrap();
    assert_eq!(largest.get::<u64>(), u64::MAX);
}

#[test]
fn values_compare_by_number() {
    let (low, high) = (NarrowValue::new::<3>(), NarrowValue::new::<7>());
    assert!(low < high);
    assert_eq!(low.max(high), high);
    assert_ne!(low, high);
}

#[test]
fn the_error_names_the_setting_and_the_rule_and_says_which_setting_it_was() {
    let error = "9".parse::<NarrowValue>().unwrap_err();
    assert_eq!(error.setting(), "narrow setting");
    assert_eq!(error.problem(), OUT_OF_RANGE);
    assert!(error.is_for::<NarrowValue>());
    assert!(!error.is_for::<Bounded<Seconds>>());
    assert!(!error.is_for::<Switch>());
    assert_eq!(error.to_string(), "narrow setting must be between 3 and 7");
    assert_eq!(
        "x".parse::<NarrowValue>().unwrap_err().to_string(),
        "narrow setting must be a whole number"
    );
    assert!(
        !"secret-text"
            .parse::<NarrowValue>()
            .unwrap_err()
            .to_string()
            .contains("secret")
    );
}

#[test]
fn the_forge_ranges_are_positive_and_non_negative() {
    assert!("0".parse::<Bounded<Positive>>().is_err());
    assert_eq!("1".parse::<Bounded<Positive>>().map(u64::from), Ok(1));
    assert_eq!("0".parse::<Bounded<NonNegative>>().map(u64::from), Ok(0));
    assert_eq!(
        "-1".parse::<Bounded<NonNegative>>().unwrap_err().problem(),
        SettingProblem::NotANumber
    );
}

#[test]
fn a_switch_reads_every_spelling_and_writes_true_or_false() {
    for (text, on) in [
        ("true", true),
        (" TRUE ", true),
        ("1", true),
        ("yes", true),
        ("On", true),
        ("false", false),
        ("0", false),
        ("no", false),
        (" off\n", false),
    ] {
        let switch: Switch = text.parse().unwrap();
        assert_eq!(switch.get(), on, "{text:?}");
        assert_eq!(switch.to_string(), on.to_string());
        assert_eq!(bool::from(switch), on);
    }
    for text in ["", "maybe", "truthy", "2"] {
        let error = text.parse::<Switch>().unwrap_err();
        assert_eq!(error.problem(), SettingProblem::NotASwitch, "{text:?}");
        assert!(error.is_for::<Switch>());
    }
}

#[test]
fn a_finite_number_refuses_infinities_and_nan() {
    assert_eq!(" 1.5 ".parse::<FiniteF32>().map(FiniteF32::get), Ok(1.5));
    assert_eq!(FiniteF32::try_from(-2.0).map(FiniteF32::get), Ok(-2.0));
    assert_eq!("1.5".parse::<FiniteF32>().unwrap().to_string(), "1.5");
    for text in ["inf", "-inf", "NaN", "x", ""] {
        let error = text.parse::<FiniteF32>().unwrap_err();
        assert_eq!(error.problem(), SettingProblem::NotFinite, "{text:?}");
        assert!(error.is_for::<FiniteF32>());
    }
    assert!(FiniteF32::try_from(f32::INFINITY).is_err());
    // Beyond `f32` is infinite and refused; below it rounds to zero.
    assert_eq!(
        "1e39".parse::<FiniteF32>().unwrap_err().problem(),
        SettingProblem::NotFinite
    );
    assert_eq!("1e-50".parse::<FiniteF32>().map(FiniteF32::get), Ok(0.0));
}

/// A constant takes exactly the values a conversion takes.
#[test]
fn a_finite_constant_takes_what_a_conversion_takes() {
    const SCALE: FiniteF32 = FiniteF32::constant(11.5);
    assert_eq!(SCALE, FiniteF32::try_from(11.5).unwrap());
    for value in [
        0.0,
        -0.0,
        -45.0,
        f32::MAX,
        f32::MIN,
        f32::MIN_POSITIVE,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
    ] {
        let constant = std::panic::catch_unwind(|| FiniteF32::constant(value));
        assert_eq!(
            constant.ok().map(FiniteF32::get).map(f32::to_bits),
            FiniteF32::try_from(value)
                .ok()
                .map(FiniteF32::get)
                .map(f32::to_bits),
            "{value}"
        );
    }
}

#[cfg(feature = "serde")]
#[test]
fn a_value_deserializes_only_inside_its_range() {
    assert_eq!(
        serde_json::from_str::<NarrowValue>("5").map(u64::from).ok(),
        Some(5)
    );
    assert_eq!(
        serde_json::to_string(&NarrowValue::new::<5>()).unwrap(),
        "5"
    );
    let error = serde_json::from_str::<NarrowValue>("8").unwrap_err();
    assert_eq!(error.to_string(), "narrow setting must be between 3 and 7");
    assert!(serde_json::from_str::<NarrowValue>("\"5\"").is_err());
    assert!(serde_json::from_str::<NarrowValue>("-1").is_err());
}

/// A duration widens into a duration setting whose range holds its own, unchanged.
#[test]
fn a_duration_widens_into_a_wider_range() {
    enum Fortnight {}
    impl Bounds for Fortnight {
        const MIN: u64 = 0;
        const MAX: u64 = 14 * 86_400;
        const NAME: &'static str = "test fortnight (seconds)";
    }
    impl DurationBounds for Fortnight {}
    let seconds: Bounded<Seconds> = "7".parse().expect("seconds");
    let wider: Bounded<Fortnight> = seconds.widen();
    assert_eq!(wider.as_secs(), 7);
}
