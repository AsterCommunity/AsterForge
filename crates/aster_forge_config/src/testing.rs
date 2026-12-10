//! Test helpers for setting types (feature `test-support`, `[dev-dependencies]` only).

use std::fmt::Debug;

use crate::system::{ConfigKey, SettingValue, validate_storage_value};

/// Asserts that a setting type stores what it reads (#512): each of `samples` parses, its
/// `Display` (the stored form) fits `T::VALUE_TYPE` (a boolean is `true` or `false`, a string
/// array is a JSON array of strings, ...) and parses back to an equal value that prints the same
/// text, and `key`'s default does the same. A stored form that does not fit its value type would
/// make every save fail the registry's output check. Call it once per setting type, with the inputs the type
/// normalizes (surrounding whitespace, other spellings) among the samples, for example
/// `assert_setting_round_trips(&TRASH_RETENTION_DAYS, &["7", " 30 ", "0030"])`.
///
/// # Panics
///
/// Panics, naming the key and the sample's position, when a sample does not parse or does not
/// read back as it was stored. The message quotes the samples and stored forms: they are test
/// data.
pub fn assert_setting_round_trips<T, R>(key: &ConfigKey<T, R>, samples: &[&str])
where
    T: SettingValue + PartialEq + Debug,
{
    let name = key.key();
    for (index, sample) in samples.iter().enumerate() {
        let what = format!("sample {index} ({sample:?})");
        if let Some(parsed) = parse_or_fail::<T>(name, &what, sample) {
            assert_stores_what_it_reads(name, &what, &parsed);
        }
    }
    assert_stores_what_it_reads(name, "the default", &key.default_value());
}

/// `text` parsed as `T`; a failed assertion when it does not parse.
fn parse_or_fail<T: SettingValue>(name: &str, what: &str, text: &str) -> Option<T> {
    let parsed = text.parse::<T>().map_err(|error| error.to_string());
    assert!(
        parsed.is_ok(),
        "{name}: {what} does not parse: {}",
        parsed.as_ref().err().map_or("", String::as_str)
    );
    parsed.ok()
}

fn assert_stores_what_it_reads<T>(name: &str, what: &str, value: &T)
where
    T: SettingValue + PartialEq + Debug,
{
    let stored = value.to_string();
    let what = format!("{what}, stored as {stored:?},");
    let fits = validate_storage_value(T::VALUE_TYPE, &stored).map_err(|error| error.to_string());
    assert!(
        fits.is_ok(),
        "{name}: {what} does not fit {}: {}",
        T::VALUE_TYPE.as_str(),
        fits.as_ref().err().map_or("", String::as_str)
    );
    if let Some(read) = parse_or_fail::<T>(name, &what, &stored) {
        assert_eq!(&read, value, "{name}: {what} reads back as another value");
        assert_eq!(
            read.to_string(),
            stored,
            "{name}: {what} is stored differently once read"
        );
    }
}
