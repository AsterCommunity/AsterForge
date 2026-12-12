//! The name key: pinned vectors of the folding and the key, the properties of the rule, and the
//! sea-orm value traits of the key column.

use aster_forge_validation::filename::normalize_name;
use aster_forge_validation::name_key::{FoldedName, NameKey};
use proptest::prelude::*;
use proptest::string::string_regex;
use sea_orm::Value;
use sea_orm::sea_query::{ArrayType, ColumnType, Nullable, ValueType};

/// `(name, key as hex)`. The keys are a persistence contract: a changed vector means stored keys
/// no longer match, which only a new tag and a product migration may do.
const PINNED: &[(&str, &str)] = &[
    // Full case folding: ß and ẞ fold to "ss".
    ("straße", "d58e0cc72230d39cd20af0e05905cb22"),
    ("STRASSE", "d58e0cc72230d39cd20af0e05905cb22"),
    ("\u{1e9e}", "bbab3a1734c34652d4720fe2ad614c37"),
    // Turkish: İ folds to i U+0307 (not the same as I); dotless ı is i, as on Windows (NTFS).
    ("\u{130}stanbul", "4dcf5b5f4a85159e07f8f8216e7a9db7"),
    ("ISTANBUL", "7468e448d1b8b203e610fa9d525b868e"),
    ("\u{131}stanbul", "7468e448d1b8b203e610fa9d525b868e"),
    // Greek final sigma.
    ("ΣΊΣΥΦΟΣ", "09dd5d3119f0428fc0c7df2a1db9e78e"),
    ("σίσυφος", "09dd5d3119f0428fc0c7df2a1db9e78e"),
    // NFC against NFD.
    ("caf\u{e9}", "d14463f8d4857d1186012aaadbaceba6"),
    ("cafe\u{301}", "d14463f8d4857d1186012aaadbaceba6"),
    // Ligature.
    ("\u{fb01}le", "177a727275a864a9001102fefef9a69a"),
    // D145: lowercase ΐ and uppercase Ϊ́ are one name only with NFC after folding.
    ("\u{390}", "42a2c49f526417cce78c48a2ea9a38ec"),
    ("\u{3aa}\u{301}", "42a2c49f526417cce78c48a2ea9a38ec"),
    // KELVIN SIGN is canonically K.
    ("\u{212a}", "f795ac54d07db24a536a8176ee3b5ab3"),
    // ǰ has no uppercase letter; J U+030C folds to it.
    ("\u{1f0}", "6b1be76fc7588cb9c3007c00ab2ac4f8"),
    ("J\u{30c}", "6b1be76fc7588cb9c3007c00ab2ac4f8"),
    // Greek iota subscript (U+0345 through the precomposed ᾳ).
    ("\u{1fb3}", "99229139bf9d34957f4ef77cf192b47a"),
    ("ΑΙ", "99229139bf9d34957f4ef77cf192b47a"),
    // NFD before folding: U+0345 written before another mark is the same text as ᾴ.
    ("\u{1fb4}", "5316b2741e943e8a875f9f9c686a57a5"),
    ("\u{3b1}\u{345}\u{301}", "5316b2741e943e8a875f9f9c686a57a5"),
    // Fullwidth letters are not ASCII letters.
    ("\u{ff21}", "75dfa8220605bb41abbbf18e9d1d89c1"),
    ("", "bd680fa56c158a53fed6c5c548a53e2d"),
];

fn hex(key: NameKey) -> String {
    aster_forge_crypto::bytes_to_hex(key.as_bytes())
}

#[test]
fn pinned_vectors_keep_their_keys() {
    for (name, expected) in PINNED {
        assert_eq!(hex(FoldedName::new(name).key()), *expected, "{name:?}");
    }
}

#[test]
fn pinned_vectors_that_share_a_key_match_each_other_and_no_other() {
    for (name, key) in PINNED {
        let folded = FoldedName::new(name);
        for (other, other_key) in PINNED {
            assert_eq!(
                folded.matches(other),
                key == other_key,
                "{name:?} {other:?}"
            );
            assert_eq!(folded == FoldedName::new(other), key == other_key);
        }
    }
}

#[test]
fn names_a_client_keeps_apart_stay_apart() {
    for (left, right) in [
        ("a", "\u{ff41}"),             // fullwidth
        ("a", "\u{e0}"),               // accents count
        ("a", "a "),                   // trailing space
        ("I", "\u{130}"),              // dotted capital I
        ("file", "file.txt"),          // different names
        ("\u{3c3}", "\u{3c3}\u{301}"), // a mark is part of the name
    ] {
        assert_ne!(
            FoldedName::new(left),
            FoldedName::new(right),
            "{left:?} {right:?}"
        );
        assert_ne!(FoldedName::new(left).key(), FoldedName::new(right).key());
    }
}

#[test]
fn debug_shows_neither_the_name_nor_the_key() {
    let folded = FoldedName::new("Secret Plans.pdf");
    assert_eq!(format!("{folded:?}"), "FoldedName(..)");
    assert_eq!(format!("{:?}", folded.key()), "NameKey(..)");
}

/// An entity deriving `serde`, as the products' models do, carries the key as 32 lowercase hex
/// characters; anything else is refused.
#[test]
fn serde_writes_hex_and_reads_exactly_sixteen_bytes() {
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Model {
        name: String,
        name_key: NameKey,
    }
    let model = Model {
        name: "straße".to_owned(),
        name_key: FoldedName::new("straße").key(),
    };
    let json = serde_json::to_string(&model).expect("serialize");
    assert_eq!(
        json,
        r#"{"name":"straße","name_key":"d58e0cc72230d39cd20af0e05905cb22"}"#
    );
    assert_eq!(
        serde_json::from_str::<Model>(&json).expect("deserialize"),
        model
    );
    for refused in [
        r#""""#,
        r#""d58e0cc72230d39cd20af0e05905cb2""#,
        r#""d58e0cc72230d39cd20af0e05905cb222""#,
        r#""D58E0CC72230D39CD20AF0E05905CB22""#,
        r#""d58e0cc72230d39cd20af0e05905cbzz""#,
        r#""é8e0cc72230d39cd20af0e05905cb22""#,
        "16",
        "[1,2,3]",
    ] {
        assert!(
            serde_json::from_str::<NameKey>(refused).is_err(),
            "{refused}"
        );
    }
    // The error names the expectation, never the input.
    let error = serde_json::from_str::<NameKey>(r#""secret-ish""#)
        .expect_err("not hex")
        .to_string();
    assert!(!error.contains("secret"), "{error}");
}

#[test]
fn the_key_column_is_sixteen_binary_bytes() {
    assert_eq!(NameKey::LEN, 16);
    assert_eq!(
        <NameKey as ValueType>::column_type(),
        ColumnType::Binary(16)
    );
    assert_eq!(<NameKey as ValueType>::array_type(), ArrayType::Bytes);
    assert_eq!(<NameKey as Nullable>::null(), Value::Bytes(None));

    let key = FoldedName::new("report.pdf").key();
    let value = Value::from(key);
    assert_eq!(value, Value::Bytes(Some(key.as_bytes().to_vec())));
    assert_eq!(<NameKey as ValueType>::try_from(value).ok(), Some(key));
}

#[test]
fn a_stored_key_of_another_length_is_refused() {
    for length in [0, 1, 15, 17, 32] {
        let value = Value::Bytes(Some(vec![7; length]));
        assert!(<NameKey as ValueType>::try_from(value).is_err(), "{length}");
    }
    assert!(<NameKey as ValueType>::try_from(Value::Bytes(None)).is_err());
    assert!(<NameKey as ValueType>::try_from(Value::String(Some("0".repeat(16)))).is_err());
    let exact = Value::Bytes(Some(vec![7; 16]));
    assert_eq!(
        <NameKey as ValueType>::try_from(exact)
            .map(|key| *key.as_bytes())
            .ok(),
        Some([7; 16])
    );
}

/// Letters with case of several scripts, combining marks and the special cases of the rule.
/// U+0345 COMBINING GREEK YPOGEGRAMMENI and the precomposed letters carrying it are left out:
/// upper-casing it gives a spacing capital iota, which changes which letter a following mark
/// belongs to, so case mapping does not respect canonical equivalence there (the module's
/// documented limit).
fn cased_text() -> impl Strategy<Value = String> {
    string_regex(
        "[a-zA-Z0-9 ._\\-À-ɏΆ-ώЀ-ӿ\u{1e00}-\u{1eff}\u{300}-\u{344}\u{346}-\u{36f}ßẞıİſﬀ-ﬆ\u{212a}\u{212b}]{0,24}",
    )
    .unwrap_or_else(|error| panic!("the strategy's regex is valid: {error}"))
}

/// File names and name keys normalize with the crate's one normalizer (#513): a decomposed file
/// name normalizes to the composed name, and the key treats both as the same name.
#[test]
fn a_decomposed_file_name_normalizes_to_the_name_its_key_matches() {
    for decomposed in [
        "cafe\u{301}.txt",
        "\u{212b}ngstr\u{f6}m",
        "a\u{302}\u{323}",
        "\u{1100}\u{1161}\u{11a8}.md",
    ] {
        let normalized = normalize_name(decomposed);
        assert_ne!(normalized, decomposed, "{decomposed:?} is not NFC");
        let folded = FoldedName::new(decomposed);
        assert!(folded.matches(&normalized), "{decomposed:?}");
        assert_eq!(
            FoldedName::new(&normalized).key(),
            folded.key(),
            "{decomposed:?}"
        );
    }
}

/// The canonical forms, through the same Unicode data as the rule.
fn nfc(text: &str) -> String {
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(text)
        .into_owned()
}

fn nfd(text: &str) -> String {
    icu_normalizer::DecomposingNormalizerBorrowed::new_nfd()
        .normalize(text)
        .into_owned()
}

/// Full upper case in the root locale, through the same Unicode data as the rule.
fn upper(text: &str) -> String {
    icu_casemap::CaseMapperBorrowed::new()
        .uppercase_to_string(text, &icu_locale_core::LanguageIdentifier::UNKNOWN)
        .into_owned()
}

/// Full lower case in the root locale, through the same Unicode data as the rule.
fn lower(text: &str) -> String {
    icu_casemap::CaseMapperBorrowed::new()
        .lowercase_to_string(text, &icu_locale_core::LanguageIdentifier::UNKNOWN)
        .into_owned()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Canonically equivalent names share a key, for any text at all.
    #[test]
    fn canonical_forms_share_a_key(name in any::<String>()) {
        let key = FoldedName::new(&name).key();
        prop_assert_eq!(FoldedName::new(&nfc(&name)).key(), key);
        prop_assert_eq!(FoldedName::new(&nfd(&name)).key(), key);
    }

    /// Changing the case or the canonical form of a name never makes another name.
    #[test]
    fn case_and_form_variants_are_one_name(name in cased_text()) {
        let folded = FoldedName::new(&name);
        for variant in [
            upper(&name),
            lower(&name),
            nfd(&upper(&name)),
            nfc(&lower(&name)),
        ] {
            prop_assert!(folded.matches(&variant), "{:?} {:?}", name, variant);
            prop_assert_eq!(FoldedName::new(&variant).key(), folded.key());
        }
    }

    /// ASCII names are one name exactly when they are equal without ASCII case: the rule adds
    /// nothing else to them.
    #[test]
    fn ascii_names_fold_like_ascii_lowercase(
        left in "[a-zA-Z0-9 ._-]{0,12}",
        right in "[a-zA-Z0-9 ._-]{0,12}",
    ) {
        let same = left.eq_ignore_ascii_case(&right);
        prop_assert_eq!(FoldedName::new(&left).matches(&right), same);
        prop_assert_eq!(FoldedName::new(&left).key() == FoldedName::new(&right).key(), same);
    }
}
