//! `wire_enum!`'s borrowed `as_str` and `Display` (#867): a known variant writes its value, an
//! unknown one its string as it came, and serde writes the same.

use super::State;

/// Every case the tests read back: the known values and unknown strings, with their wire text.
fn cases() -> [(State, &'static str); 5] {
    [
        (State::Ready, "ready"),
        (State::InProgress, "in-progress"),
        (State::Unknown(String::from("future")), "future"),
        (State::Unknown(String::from("READY")), "READY"),
        (State::Unknown(String::new()), ""),
    ]
}

#[test]
fn as_str_is_the_wire_string() {
    for (state, wire) in cases() {
        assert_eq!(state.as_str(), wire, "{state:?}");
        assert_eq!(State::from(wire.to_owned()), state, "{wire:?}");
    }
}

#[test]
fn display_writes_as_str() {
    for (state, wire) in cases() {
        assert_eq!(state.to_string(), wire, "{state:?}");
        assert_eq!(format!("<{state}>"), format!("<{}>", state.as_str()));
    }
}

#[test]
fn serde_writes_as_str_and_reads_it_back() {
    for (state, wire) in cases() {
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json, serde_json::json!(wire), "{state:?}");
        assert_eq!(serde_json::from_value::<State>(json).unwrap(), state);
    }
}

mod shadowed {
    /// A caller trait whose `as_str(&self)` method probing would find before the inherent one.
    trait AsStr {
        fn as_str(&self) -> &'static str;
    }

    wire_enum! { enum Local { Known => "known" } }

    impl AsStr for Local {
        fn as_str(&self) -> &'static str {
            "shadowed"
        }
    }

    #[test]
    fn display_and_serde_use_the_inherent_as_str() {
        assert_eq!(AsStr::as_str(&Local::Known), "shadowed");
        assert_eq!(Local::Known.to_string(), "known");
        assert_eq!(
            serde_json::to_value(Local::Unknown("other".to_owned())).unwrap(),
            serde_json::json!("other")
        );
    }
}

/// The expansion names everything by absolute path, so it compiles without the prelude.
#[no_implicit_prelude]
mod no_prelude {
    crate::wire_enum! {
        /// Declared where nothing is imported.
        enum Bare {
            /// The only known value.
            Only => "only",
        }
    }

    #[::core::prelude::v1::test]
    fn expands_without_the_prelude() {
        ::core::assert_eq!(Bare::Only.as_str(), "only");
        let unknown =
            Bare::Unknown(<::std::string::String as ::core::convert::From<&str>>::from("other"));
        ::core::assert_eq!(unknown.as_str(), "other");
        ::core::assert_eq!(::std::string::ToString::to_string(&unknown), "other");
    }
}

mod declared {
    wire_enum! {
        /// Declared in a child module with crate visibility.
        pub(crate) enum Visible {
            /// The only known value.
            One => "one",
        }
    }
}

/// `as_str` takes the enum's visibility: a sibling module reaches it.
#[test]
fn as_str_takes_the_enum_visibility() {
    assert_eq!(declared::Visible::One.as_str(), "one");
}
