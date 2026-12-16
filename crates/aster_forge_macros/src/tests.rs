//! Wire representation and macro hygiene boundary tests; `str_enum!` in `tests/str_enum.rs`.

wire_enum! {
    /// Test-only product state.
    pub(crate) enum State {
        /// Ready state.
        Ready => "ready",
        /// Hyphenated wire value.
        InProgress => "in-progress",
    }
}

#[test]
fn known_values_roundtrip_as_strings() {
    for (wire, expected) in [("ready", State::Ready), ("in-progress", State::InProgress)] {
        assert_eq!(State::from(wire.to_owned()), expected);
        assert_eq!(std::string::String::from(expected.clone()), wire);
        assert_eq!(
            serde_json::from_value::<State>(serde_json::json!(wire)).unwrap(),
            expected
        );
        assert_eq!(
            serde_json::to_value(expected).unwrap(),
            serde_json::json!(wire)
        );
    }
}

#[test]
fn unknown_strings_remain_exact_and_case_sensitive() {
    for wire in [
        "",
        "READY",
        "future",
        " ready ",
        "🚀",
        "a\0b",
        "line\nbreak",
        "\"quoted\"",
    ] {
        let expected = State::Unknown(wire.to_owned());
        assert_eq!(State::from(wire.to_owned()), expected);
        let json = serde_json::to_string(wire).unwrap();
        let parsed: State = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, expected);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
        assert_eq!(std::string::String::from(parsed), wire);
    }
    let long = "x".repeat(65_536);
    let state: State = serde_json::from_value(serde_json::json!(long)).unwrap();
    assert_eq!(std::string::String::from(state), long);
}

#[test]
fn non_string_json_is_rejected() {
    for wire in ["null", "true", "0", "[]", "{}", "{\"Unknown\":\"future\"}"] {
        assert!(serde_json::from_str::<State>(wire).is_err());
    }
}

#[test]
fn as_str_and_display_borrow_the_wire_value() {
    for (wire, state) in [("ready", State::Ready), ("in-progress", State::InProgress)] {
        assert_eq!(state.as_str(), wire);
        assert_eq!(state.to_string(), wire);
        assert_eq!(state.as_str(), std::string::String::from(state.clone()));
    }
    for wire in ["", "READY", "future", "🚀", "a\0b", "line\nbreak"] {
        let state = State::Unknown(wire.to_owned());
        let State::Unknown(retained) = &state else {
            panic!("a known variant where `Unknown` was built");
        };
        // Borrowed from the retained string, not rebuilt: same bytes at the same address.
        assert_eq!(state.as_str(), retained.as_str());
        assert!(std::ptr::eq(state.as_str().as_ptr(), retained.as_ptr()));
        assert_eq!(state.to_string(), wire);
        assert_eq!(state.as_str(), std::string::String::from(state.clone()));
    }
}

mod shadowed {
    // Generated code must not capture caller-local String or From names.
    struct String;
    trait From {}
    impl From for String {}
    wire_enum! { enum Local { Known => "known" } }

    /// A caller trait whose `as_str(&self)` method probing would find before the inherent one.
    trait AsStr {
        fn as_str(&self) -> &'static str;
    }

    impl AsStr for Local {
        fn as_str(&self) -> &'static str {
            "shadowed"
        }
    }

    fn uses_shadowed_trait<T: From>() {}

    #[test]
    fn generated_paths_are_hygienic() {
        uses_shadowed_trait::<String>();
        let value = Local::from(std::string::String::from("known"));
        assert_eq!(
            serde_json::to_value(&value).unwrap(),
            serde_json::json!("known")
        );
        // The inherent `as_str`, not the caller's trait; `Display` writes that one.
        assert_eq!(AsStr::as_str(&value), "shadowed");
        assert_eq!(value.as_str(), "known");
        assert_eq!(value.to_string(), "known");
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
        let known = Bare::Only;
        ::core::assert_eq!(known.as_str(), "only");
        ::core::assert_eq!(<Bare as ::std::string::ToString>::to_string(&known), "only");
        let unknown =
            Bare::Unknown(<::std::string::String as ::core::convert::From<&str>>::from("future"));
        ::core::assert_eq!(unknown.as_str(), "future");
        ::core::assert_eq!(
            <Bare as ::std::string::ToString>::to_string(&unknown),
            "future"
        );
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
    assert_eq!(
        declared::Visible::Unknown("future".to_owned()).as_str(),
        "future"
    );
}

mod str_enum;
mod str_enum_schema;
mod str_enum_value_type;
