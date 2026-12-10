use std::collections::HashMap;
use std::error::Error;

use aster_forge_utils::setting::{
    Bounded, Bounds, CountBounds, FiniteF32, SettingError, SettingProblem, Switch,
};
use aster_forge_validation::display::{DisplayText, PublicAssetUrl, TextBounds};
use aster_forge_validation::email::policy::EmailPolicyList;

use super::{ConfigKey, MultilineText, SettingValue, StringList};
use crate::{
    ConfigCoreError, ConfigValueProblem,
    system::{CheckedValue, ConfigDefinition, ConfigRegistry, ConfigValueType, RegistryLookup},
};

enum RetentionDays {}

impl Bounds for RetentionDays {
    const MIN: u64 = 1;
    const MAX: u64 = 3650;
    const NAME: &'static str = "retention (days)";
}

impl CountBounds for RetentionDays {}

crate::define_config_registry! {
    static REGISTRY: ConfigRegistry<Registry> = [SETTINGS];
}
crate::define_config_group! {
    const SETTINGS: ConfigGroup<Registry>;
    const RETENTION: Bounded<RetentionDays> = ("retention_days", Bounded::new::<7>);
    const SIGNUP: Switch = ("signup_open", || Switch::from(false));
    const STRICT: bool = ("strict", || true);
    const RATIO: FiniteF32 = ("ratio", || FiniteF32::try_from(0.5).unwrap());
    const TITLE: String = ("title", String::new);
    const FOOTER: MultilineText = ("footer", MultilineText::default);
    const DOMAINS: StringList = ("domains", || StringList(vec!["example.com".to_owned()]));
}

fn stored(key: &str, value: &str) -> RegistryLookup<Registry, HashMap<String, String>> {
    stored_in(&REGISTRY, key, value)
}

/// `key` stored as `value`, read as the values of `registry`.
fn stored_in<R: 'static>(
    registry: &ConfigRegistry<R>,
    key: &str,
    value: &str,
) -> RegistryLookup<R, HashMap<String, String>> {
    registry.lookup(HashMap::from([(key.to_owned(), value.to_owned())]))
}

/// Every message in the error's chain, joined.
fn chain_text(error: &(dyn Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

#[test]
fn definition_value_type_comes_from_the_setting_type() {
    let types = [
        (
            *RETENTION.declaration().definition(),
            ConfigValueType::Number,
        ),
        (*SIGNUP.declaration().definition(), ConfigValueType::Boolean),
        (*STRICT.declaration().definition(), ConfigValueType::Boolean),
        (*RATIO.declaration().definition(), ConfigValueType::Number),
        (*TITLE.declaration().definition(), ConfigValueType::String),
        (
            *FOOTER.declaration().definition(),
            ConfigValueType::Multiline,
        ),
        (
            *DOMAINS.declaration().definition(),
            ConfigValueType::StringArray,
        ),
    ];
    for (definition, value_type) in types {
        assert_eq!(definition.value_type(), value_type, "{}", definition.key());
    }
    assert_eq!(
        <Bounded<RetentionDays> as SettingValue>::VALUE_TYPE,
        ConfigValueType::Number
    );
}

#[test]
fn defaults_are_stored_as_the_type_displays_them() {
    let defaults: Vec<(&str, String)> = REGISTRY
        .definitions()
        .map(|definition: &ConfigDefinition| (definition.key(), definition.default_storage()))
        .collect();
    assert_eq!(
        defaults,
        [
            ("retention_days", "7".to_owned()),
            ("signup_open", "false".to_owned()),
            ("strict", "true".to_owned()),
            ("ratio", "0.5".to_owned()),
            ("title", String::new()),
            ("footer", String::new()),
            ("domains", r#"["example.com"]"#.to_owned()),
        ]
    );
    // The seed rows pass the setting's own write check.
    assert_eq!(REGISTRY.default_seed_records().unwrap().len(), 7);
}

#[test]
fn read_returns_the_default_when_nothing_is_stored() {
    let empty = REGISTRY.lookup(HashMap::<String, String>::new());
    assert_eq!(RETENTION.read(&empty).unwrap().get::<u32>(), 7);
    assert!(!SIGNUP.read(&empty).unwrap().get());
    assert_eq!(DOMAINS.read(&empty).unwrap().0, ["example.com"]);
    assert_eq!(RETENTION.default_value().get::<u32>(), 7);
    assert_eq!(RETENTION.key(), "retention_days");
}

#[test]
fn read_parses_the_stored_value() {
    assert_eq!(
        RETENTION
            .read(&stored("retention_days", " 30 "))
            .unwrap()
            .get::<u32>(),
        30
    );
    assert!(SIGNUP.read(&stored("signup_open", "true")).unwrap().get());
    assert_eq!(
        FOOTER.read(&stored("footer", "a\n b ")).unwrap(),
        MultilineText("a\n b ".to_owned())
    );
    assert_eq!(
        DOMAINS
            .read(&stored("domains", r#"["a.example", "b.example"]"#))
            .unwrap()
            .0,
        ["a.example", "b.example"]
    );
}

#[test]
fn read_refusal_names_the_key_and_carries_the_typed_cause_without_the_value() {
    let error = RETENTION
        .read(&stored("retention_days", "secret-9999"))
        .unwrap_err();
    assert_eq!(error.key(), "retention_days");
    assert_eq!(
        error.to_string(),
        "the stored value of retention_days is invalid"
    );
    let cause = error
        .source()
        .and_then(|source| source.downcast_ref::<SettingError>())
        .expect("the cause is the type's parse error");
    assert!(cause.is_for::<Bounded<RetentionDays>>());
    assert_eq!(cause.problem(), SettingProblem::NotANumber);
    let text = chain_text(&error);
    assert!(!text.contains("secret"), "{text}");
    let debug = format!("{error:?}");
    assert!(!debug.contains("secret"), "{debug}");

    let error = RETENTION.read(&stored("retention_days", "0")).unwrap_err();
    let cause = error
        .source()
        .and_then(|source| source.downcast_ref::<SettingError>())
        .expect("the cause is the type's parse error");
    assert_eq!(
        cause.problem(),
        SettingProblem::OutOfRange { min: 1, max: 3650 }
    );

    let error = DOMAINS
        .read(&stored("domains", r#"{"secret": 1}"#))
        .unwrap_err();
    assert_eq!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<ConfigValueProblem>()),
        Some(&ConfigValueProblem::NotStringArray { found: "object" })
    );
    assert!(!chain_text(&error).contains("secret"));
}

#[test]
fn write_check_stores_the_parsed_value_as_the_type_displays_it() {
    let lookup = REGISTRY.lookup(HashMap::<String, String>::new());
    let normalize = |key: &str, value: &str| {
        REGISTRY
            .normalize_value(&lookup, key, value)
            .map(CheckedValue::into_stored)
    };

    assert_eq!(normalize("retention_days", " 30 ").unwrap(), "30");
    assert_eq!(normalize("retention_days", "0030").unwrap(), "30");
    assert_eq!(normalize("signup_open", " true ").unwrap(), "true");
    assert_eq!(normalize("strict", "false").unwrap(), "false");
    assert_eq!(normalize("ratio", " 0.25 ").unwrap(), "0.25");
    assert_eq!(
        normalize("title", " kept as given ").unwrap(),
        " kept as given "
    );
    assert_eq!(normalize("footer", "a\n b ").unwrap(), "a\n b ");
    assert_eq!(
        normalize("domains", r#" [ "a.example" , "b.example" ] "#).unwrap(),
        r#"["a.example","b.example"]"#
    );
    assert_eq!(normalize("domains", "[]").unwrap(), "[]");
}

#[test]
fn write_check_refuses_with_the_key_and_the_typed_cause() {
    let lookup = REGISTRY.lookup(HashMap::<String, String>::new());

    for refused in ["0", "3651", "-3", "2.5"] {
        let error = REGISTRY
            .normalize_value(&lookup, "retention_days", refused)
            .unwrap_err();
        let ConfigCoreError::InvalidTypedValue { key, source } = &error else {
            panic!("{refused}: unexpected {error:?}");
        };
        assert_eq!(key, "retention_days");
        let cause = source
            .downcast_ref::<SettingError>()
            .expect("the cause is the type's parse error");
        assert!(cause.is_for::<Bounded<RetentionDays>>(), "{refused}");
        assert_eq!(
            error.to_string(),
            "config retention_days is not a valid value of its setting type"
        );
        assert!(chain_text(&error).starts_with("config retention_days"));
    }

    // Text that is not a number never reaches the type: the structure check refuses it, and
    // neither refusal quotes the value.
    let error = REGISTRY
        .normalize_value(&lookup, "retention_days", "secret")
        .unwrap_err();
    assert!(matches!(
        &error,
        ConfigCoreError::InvalidValue {
            problem: ConfigValueProblem::NotFiniteNumber,
            ..
        }
    ));
    assert!(!chain_text(&error).contains("secret"));
    let error = REGISTRY
        .normalize_value(&lookup, "retention_days", "-3")
        .unwrap_err();
    assert!(!format!("{} {error:?}", chain_text(&error)).contains("-3"));

    // A refusal the storage shape already catches keeps its structural classification.
    assert!(matches!(
        REGISTRY.normalize_value(&lookup, "domains", r#""a.example""#),
        Err(ConfigCoreError::InvalidValue {
            problem: ConfigValueProblem::NotStringArray { found: "string" },
            ..
        })
    ));
    assert!(matches!(
        REGISTRY.normalize_value(&lookup, "signup_open", "yes"),
        Err(ConfigCoreError::InvalidValue {
            problem: ConfigValueProblem::NotBoolean,
            ..
        })
    ));
}

#[test]
fn what_the_write_check_stores_reads_back_as_the_same_value() {
    let lookup = REGISTRY.lookup(HashMap::<String, String>::new());
    for (key, given) in [
        ("retention_days", " 0042 "),
        ("signup_open", "true"),
        ("ratio", "1e-1"),
        ("domains", r#"["z.example","a.example"]"#),
        ("footer", "line\nline"),
    ] {
        let saved = REGISTRY.normalize_value(&lookup, key, given).unwrap();
        // Saving what was saved changes nothing.
        assert_eq!(
            REGISTRY
                .normalize_value(&lookup, key, saved.as_str())
                .unwrap(),
            saved,
            "{key}"
        );
    }
    let saved = REGISTRY
        .normalize_value(&lookup, "retention_days", " 0042 ")
        .unwrap()
        .into_stored();
    assert_eq!(
        RETENTION
            .read(&stored("retention_days", &saved))
            .unwrap()
            .get::<u32>(),
        42
    );
}

#[test]
fn string_list_and_multiline_text_round_trip() {
    let list: StringList = r#"["a", "b\"quoted\""]"#.parse().unwrap();
    assert_eq!(list.0, ["a", "b\"quoted\""]);
    assert_eq!(list.to_string(), r#"["a","b\"quoted\""]"#);
    assert_eq!(list.to_string().parse::<StringList>().unwrap(), list);
    assert_eq!(
        "[1]".parse::<StringList>(),
        Err(ConfigValueProblem::NonStringItem {
            index: 0,
            found: "number"
        })
    );

    let text: MultilineText = " a\r\nb ".parse().unwrap();
    assert_eq!(text.to_string(), " a\r\nb ");
}

#[test]
fn config_key_debug_shows_only_the_key() {
    let debug = format!("{DOMAINS:?}");
    assert!(debug.contains("\"domains\""), "{debug}");
    assert!(!debug.contains("example.com"), "{debug}");
}

crate::define_config_registry! {
    static FORGE_TEXT: ConfigRegistry<ForgeText> = [FORGE_TEXT_SETTINGS];
}
crate::define_config_group! {
    const FORGE_TEXT_SETTINGS: ConfigGroup<ForgeText>;
    const GRAVATAR: aster_forge_utils::avatar::GravatarBaseUrl =
        ("gravatar_base_url", aster_forge_utils::avatar::GravatarBaseUrl::default);
    const SITE: aster_forge_utils::url::PublicSiteOrigins =
        ("public_site_url", aster_forge_utils::url::PublicSiteOrigins::default);
}

/// Forge's own text settings keep the stored forms their normalizers wrote: what is stored parses
/// back unchanged.
#[test]
fn forge_text_settings_check_and_store_their_canonical_form() {
    use aster_forge_utils::avatar::DEFAULT_GRAVATAR_BASE_URL;

    assert_eq!(
        GRAVATAR.declaration().definition().value_type(),
        ConfigValueType::String
    );
    assert_eq!(
        SITE.declaration().definition().value_type(),
        ConfigValueType::StringArray
    );
    assert_eq!(
        GRAVATAR.declaration().definition().default_storage(),
        DEFAULT_GRAVATAR_BASE_URL
    );
    assert_eq!(SITE.declaration().definition().default_storage(), "[]");

    let lookup = FORGE_TEXT.lookup(HashMap::<String, String>::new());
    let saved = FORGE_TEXT
        .normalize_value(
            &lookup,
            "public_site_url",
            r#"[" HTTPS://A.example/ ", ""]"#,
        )
        .unwrap()
        .into_stored();
    assert_eq!(saved, r#"["https://a.example"]"#);
    assert_eq!(
        FORGE_TEXT
            .normalize_value(&lookup, "public_site_url", &saved)
            .unwrap()
            .as_str(),
        saved
    );
    assert_eq!(
        SITE.read(&stored_in(&FORGE_TEXT, "public_site_url", &saved))
            .unwrap()
            .as_slice(),
        ["https://a.example"]
    );
    assert!(matches!(
        FORGE_TEXT.normalize_value(&lookup, "public_site_url", r#"["*"]"#),
        Err(ConfigCoreError::InvalidTypedValue { .. })
    ));
    assert_eq!(
        FORGE_TEXT
            .normalize_value(&lookup, "gravatar_base_url", " https://m.example/avatar/ ")
            .unwrap()
            .as_str(),
        "https://m.example/avatar"
    );
}

crate::define_config_registry! {
    static VALIDATION_TEXT: ConfigRegistry<ValidationText> = [VALIDATION_TEXT_SETTINGS];
}
crate::define_config_group! {
    const VALIDATION_TEXT_SETTINGS: ConfigGroup<ValidationText>;
    const TITLE_TEXT: DisplayText<Title> = ("branding_title", DisplayText::default);
    const FAVICON: PublicAssetUrl<Title> = ("branding_favicon_url", PublicAssetUrl::default);
    const ALLOW: EmailPolicyList = ("auth_local_email_allowlist", EmailPolicyList::default);
}

/// The validation text settings' bound: 8 bytes.
enum Title {}
impl TextBounds for Title {
    const MAX_BYTES: usize = 8;
    const NAME: &'static str = "branding_title";
}

/// The validation crate's text settings through a registry: the trimmed or canonical form is
/// stored, reads back, and a refusal is the typed `ValidationError`.
#[test]
fn validation_text_settings_check_and_store_their_canonical_form() {
    use aster_forge_validation::ValidationError;

    assert_eq!(
        ALLOW.declaration().definition().value_type(),
        ConfigValueType::StringArray
    );
    assert_eq!(ALLOW.declaration().definition().default_storage(), "[]");
    let lookup = VALIDATION_TEXT.lookup(HashMap::<String, String>::new());
    let normalize = |key: &str, value: &str| {
        VALIDATION_TEXT
            .normalize_value(&lookup, key, value)
            .map(CheckedValue::into_stored)
    };

    assert_eq!(normalize("branding_title", "  Aster  ").unwrap(), "Aster");
    assert_eq!(
        normalize("branding_favicon_url", " /i.svg ").unwrap(),
        "/i.svg"
    );
    let saved = normalize(
        "auth_local_email_allowlist",
        r#"[" B@X.example ", "@a.example"]"#,
    )
    .unwrap();
    assert_eq!(saved, r#"["a.example","b@x.example"]"#);
    assert_eq!(
        normalize("auth_local_email_allowlist", &saved).unwrap(),
        saved
    );
    assert!(
        ALLOW
            .read(&stored_in(
                &VALIDATION_TEXT,
                "auth_local_email_allowlist",
                &saved
            ))
            .unwrap()
            .matches("b@x.example", "x.example")
    );

    let error = normalize("branding_title", "secret-title").unwrap_err();
    let ConfigCoreError::InvalidTypedValue { key, source } = &error else {
        panic!("unexpected {error:?}");
    };
    assert_eq!(key, "branding_title");
    assert!(source.downcast_ref::<ValidationError>().is_some());
    assert!(!chain_text(&error).contains("secret"));
}

/// Every setting type Forge ships stores what it reads, its defaults included.
#[test]
fn forge_setting_types_store_what_they_read() {
    use aster_forge_utils::avatar::GravatarBaseUrl;
    use aster_forge_utils::url::PublicSiteOrigins;
    use aster_forge_validation::display::{DisplayText, PublicAssetUrl, TextBounds};
    use aster_forge_validation::email::policy::EmailPolicyList;

    use crate::testing::assert_setting_round_trips;

    enum Text {}
    impl TextBounds for Text {
        const MAX_BYTES: usize = 64;
        const NAME: &'static str = "text";
    }

    const GRAVATAR: ConfigKey<GravatarBaseUrl, ()> =
        ConfigKey::new("gravatar_base_url", GravatarBaseUrl::default);
    const SITE: ConfigKey<PublicSiteOrigins, ()> =
        ConfigKey::new("public_site_url", PublicSiteOrigins::default);
    const TITLE_TEXT: ConfigKey<DisplayText<Text>, ()> =
        ConfigKey::new("branding_title", DisplayText::default);
    const ASSET: ConfigKey<PublicAssetUrl<Text>, ()> =
        ConfigKey::new("branding_favicon_url", PublicAssetUrl::default);
    const POLICY: ConfigKey<EmailPolicyList, ()> =
        ConfigKey::new("auth_local_email_allowlist", EmailPolicyList::default);

    assert_setting_round_trips(&RETENTION, &["1", " 30 ", "0030", "3650"]);
    assert_setting_round_trips(&SIGNUP, &["true", "false", " on ", "0", "YES"]);
    assert_setting_round_trips(&STRICT, &["true", "false"]);
    assert_setting_round_trips(&RATIO, &["0.25", " 1e-1 ", "-3", "0"]);
    assert_setting_round_trips(&TITLE, &["", " kept as given "]);
    assert_setting_round_trips(&FOOTER, &["a\n b ", "a\r\nb"]);
    assert_setting_round_trips(&DOMAINS, &[r#" [ "a.example" , "b\"q" ] "#, "[]"]);
    assert_setting_round_trips(&GRAVATAR, &["", " https://m.example/avatar/ "]);
    assert_setting_round_trips(
        &SITE,
        &[r#"[" HTTPS://A.example/ ", "", "https://a.example"]"#, "[]"],
    );
    assert_setting_round_trips(&TITLE_TEXT, &["  Aster  ", ""]);
    assert_setting_round_trips(&ASSET, &[" /i.svg?v=1 ", "", "https://cdn.example/i.svg"]);
    assert_setting_round_trips(&POLICY, &[r#"[" B@X.example ", "@a.example", ""]"#, "[]"]);
}

/// A boolean type that stores `on`/`off` reads its own stored form back, but no boolean row can
/// hold it: the helper refuses it, as the registry's output check would refuse every save.
#[test]
#[should_panic(expected = "does not fit boolean")]
fn the_round_trip_helper_refuses_a_stored_form_that_does_not_fit_its_value_type() {
    #[derive(Debug, PartialEq)]
    struct OnOff(bool);

    impl std::str::FromStr for OnOff {
        type Err = ConfigValueProblem;

        fn from_str(value: &str) -> Result<Self, Self::Err> {
            match value.trim() {
                "on" => Ok(Self(true)),
                "off" => Ok(Self(false)),
                _ => Err(ConfigValueProblem::NotBoolean),
            }
        }
    }

    impl std::fmt::Display for OnOff {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(if self.0 { "on" } else { "off" })
        }
    }

    impl SettingValue for OnOff {
        const VALUE_TYPE: ConfigValueType = ConfigValueType::Boolean;
    }

    const ON_OFF: ConfigKey<OnOff, ()> = ConfigKey::new("on_off", || OnOff(false));
    crate::testing::assert_setting_round_trips(&ON_OFF, &["on"]);
}

aster_forge_macros::str_enum! {
    /// A closed-set setting, as a product declares one (#519).
    enum PreviewEngine {
        /// The 3D renderer.
        Skin3d => "skin-3d",
        /// The 2D renderer.
        Skin2d => "skin-2d",
    }
}

impl SettingValue for PreviewEngine {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::StringEnum;
}

crate::define_config_registry! {
    static ENGINE_REGISTRY: ConfigRegistry<EngineRegistry> = [ENGINE_SETTINGS];
}
crate::define_config_group! {
    const ENGINE_SETTINGS: ConfigGroup<EngineRegistry>;
    const ENGINE: PreviewEngine = ("texture_preview_engine", || PreviewEngine::Skin3d);
}

/// A `str_enum!` type is a setting with one `SettingValue` line: it round-trips, a saved value
/// is checked, and an unknown one is refused with the type's error, which lists the values.
#[test]
fn a_str_enum_type_is_a_setting() {
    use aster_forge_macros::StrEnumError;

    use crate::testing::assert_setting_round_trips;

    let values: Vec<&str> = PreviewEngine::ALL
        .iter()
        .map(|engine| engine.as_str())
        .collect();
    assert_eq!(values, ["skin-3d", "skin-2d"]);
    assert_setting_round_trips(&ENGINE, &values);
    assert_eq!(
        ENGINE.declaration().definition().value_type(),
        ConfigValueType::StringEnum
    );
    assert_eq!(
        ENGINE.declaration().definition().default_storage(),
        "skin-3d"
    );

    let lookup = ENGINE_REGISTRY.lookup(HashMap::<String, String>::new());
    assert_eq!(
        ENGINE_REGISTRY
            .normalize_value(&lookup, "texture_preview_engine", "skin-2d")
            .unwrap()
            .as_str(),
        "skin-2d"
    );
    let error = ENGINE_REGISTRY
        .normalize_value(&lookup, "texture_preview_engine", "secret-engine")
        .unwrap_err();
    let ConfigCoreError::InvalidTypedValue { key, source } = &error else {
        panic!("unexpected {error:?}");
    };
    assert_eq!(key, "texture_preview_engine");
    assert_eq!(
        source
            .downcast_ref::<StrEnumError>()
            .map(StrEnumError::allowed),
        Some(["skin-3d", "skin-2d"].as_slice())
    );
    assert!(!chain_text(&error).contains("secret"));
    // Exact values only: no trimming, and no legacy single-item array (#399's wrapper does that).
    for refused in [" skin-2d", r#"["skin-2d"]"#] {
        assert!(
            matches!(
                ENGINE_REGISTRY.normalize_value(&lookup, "texture_preview_engine", refused),
                Err(ConfigCoreError::InvalidTypedValue { .. })
            ),
            "{refused}"
        );
    }
    assert_eq!(
        ENGINE
            .read(&stored_in(
                &ENGINE_REGISTRY,
                "texture_preview_engine",
                "skin-2d"
            ))
            .unwrap(),
        PreviewEngine::Skin2d
    );
}

#[test]
fn a_sealed_secret_stores_what_it_reads() {
    use crate::system::SealedSecret;

    const SEALED: ConfigKey<SealedSecret, ()> = ConfigKey::new("sealed", SealedSecret::default);
    crate::testing::assert_setting_round_trips(
        &SEALED,
        &["", "v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw"],
    );
    assert_eq!(
        format!("{:?}", SealedSecret::default()),
        "SealedSecret { set: false }"
    );
    let set: SealedSecret = "v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw"
        .parse()
        .unwrap();
    assert_eq!(format!("{set:?}"), "SealedSecret { set: true }");
    assert!(set.envelope().is_some());
}
