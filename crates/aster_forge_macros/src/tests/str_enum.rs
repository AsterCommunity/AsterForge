//! `str_enum!`: a closed set refuses every string it does not list.

use std::collections::HashSet;
use std::str::FromStr;

use crate::StrEnumError;

str_enum! {
    /// Test-only setting.
    pub(crate) enum Mode {
        /// Fast mode.
        Fast => "fast",
        /// Hyphenated value.
        HighQuality => "high-quality",
        /// Unicode value.
        Rocket => "🚀",
    }
}

#[test]
fn values_round_trip_through_as_str_display_and_from_str() {
    assert_eq!(Mode::ALL, [Mode::Fast, Mode::HighQuality, Mode::Rocket]);
    for (value, mode) in [
        ("fast", Mode::Fast),
        ("high-quality", Mode::HighQuality),
        ("🚀", Mode::Rocket),
    ] {
        assert_eq!(mode.as_str(), value);
        assert_eq!(mode.to_string(), value);
        assert_eq!(Mode::from_str(value), Ok(mode));
    }
    // Copy, Hash and Eq are derived.
    let set: HashSet<Mode> = Mode::ALL.iter().copied().collect();
    assert_eq!(set.len(), 3);
}

#[test]
fn any_other_string_is_refused_without_quoting_it() {
    for refused in [
        "",
        "FAST",
        " fast",
        "fast ",
        "high_quality",
        "slow",
        "secret-value",
        "a\0b",
    ] {
        let error = Mode::from_str(refused).unwrap_err();
        assert_eq!(
            error,
            StrEnumError::__new("Mode", &["fast", "high-quality", "🚀"]),
            "{refused:?}"
        );
        assert_eq!(error.type_name(), "Mode");
        assert_eq!(error.allowed(), ["fast", "high-quality", "🚀"]);
        assert_eq!(
            error.to_string(),
            "Mode must be one of: fast, high-quality, 🚀"
        );
        let debug = format!("{error:?}");
        assert!(!debug.contains("secret"), "{debug}");
    }
    let error: &dyn std::error::Error = &Mode::from_str("slow").unwrap_err();
    assert!(error.source().is_none());
}

#[test]
fn serde_uses_the_values_and_refuses_the_rest() {
    for mode in Mode::ALL {
        let json = serde_json::to_string(mode).unwrap();
        assert_eq!(json, format!("\"{}\"", mode.as_str()));
        assert_eq!(serde_json::from_str::<Mode>(&json).unwrap(), *mode);
    }
    for refused in [
        "\"slow\"",
        "\"secret-value\"",
        "\"Fast\"",
        "null",
        "1",
        "true",
        "[]",
        "{}",
        "{\"Fast\":null}",
    ] {
        let error = serde_json::from_str::<Mode>(refused).unwrap_err();
        assert!(!error.to_string().contains("secret"), "{error}");
    }
    let error = serde_json::from_str::<Mode>("\"slow\"").unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("Mode must be one of: fast, high-quality, 🚀"),
        "{error}"
    );
}

mod shadowed {
    // Generated code must not capture caller-local names.
    struct String;
    trait FromStr {}
    trait Display {}
    impl FromStr for String {}
    impl Display for String {}
    str_enum! { enum Local { Known => "known" } }

    fn uses_shadowed_traits<T: FromStr + Display>() {}

    #[test]
    fn generated_paths_are_hygienic() {
        uses_shadowed_traits::<String>();
        assert_eq!("known".parse::<Local>(), Ok(Local::Known));
        assert_eq!(Local::ALL, [Local::Known]);
        assert_eq!(Local::Known.to_string(), "known");
        assert_eq!(
            serde_json::to_value(Local::Known).unwrap(),
            serde_json::json!("known")
        );
    }
}
