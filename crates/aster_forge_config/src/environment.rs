//! Which configuration keys the environment sets, read as config-rs reads it: the one answer to
//! the `env_sets_key` question `generated_secrets::ensure_generated_secrets` and
//! `config_migrations::migrate_config` ask.

use std::collections::BTreeSet;
use std::ffi::OsString;

/// The separator between the prefix and the key's segments in an environment variable's name, as
/// products pass it to config-rs (`Environment::with_prefix(prefix).separator("__")`).
pub const ENVIRONMENT_SEPARATOR: &str = "__";

/// The configuration keys a set of environment variables sets through config-rs's
/// `Environment::with_prefix(prefix).separator("__")` source, for the `env_sets_key` parameter
/// of `ensure_generated_secrets` and `migrate_config`: `|path| keys.sets(path)`.
///
/// It reads names exactly as config-rs 0.15 does (`Environment::collect` in `src/env.rs`, with
/// the defaults products keep: no separate prefix separator, no kept prefix, empty values not
/// ignored, no case conversion), then places each key as `source::set_value` does:
///
/// - a name that is not valid Unicode is skipped;
/// - the whole name is lowercased (Unicode lowercase), so the variable's case does not matter,
///   and a variable only ever sets a lowercase key: configuration keys are case-sensitive, so
///   `Auth.Key` in a file is not the `auth.key` any variable sets;
/// - it must start with the lowercased `<prefix>__`, which is removed;
/// - every `__` in the rest, left to right, becomes `.`, and a `.` already in the name stays one,
///   so `ASTER__AUTH__MFA_SECRET_KEY`, `aster__auth.mfa_secret_key` and
///   `Aster__Auth__Mfa_Secret_Key` all set `auth.mfa_secret_key`;
/// - the result is parsed as a config-rs path (`src/path/parser.rs`): identifiers of ASCII
///   letters, digits, `_` and `-`, joined by `.`, each optionally followed by array subscripts
///   (`[0]`, `[-1]`); `old[0]` sets an element of `old`. Anything else (a non-ASCII letter, an
///   empty segment) is set as one literal top-level key, so `état.key` sets no `état` table;
/// - the value does not matter: an empty value sets the key too.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvironmentKeys {
    /// The parsed path of each key the variables set.
    keys: BTreeSet<Vec<Segment>>,
}

/// One step of a config-rs path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Segment {
    /// A table key, lowercased.
    Key(String),
    /// An array subscript.
    Index(isize),
}

impl EnvironmentKeys {
    /// The keys the process environment sets under `prefix` (`"ASTER"`).
    #[must_use]
    pub fn from_process(prefix: &str) -> Self {
        Self::from_names(prefix, std::env::vars_os().map(|(name, _)| name))
    }

    /// The keys the variables named `names` set under `prefix`.
    #[must_use]
    pub fn from_names(prefix: &str, names: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        let prefix = format!("{prefix}{ENVIRONMENT_SEPARATOR}").to_lowercase();
        let keys = names
            .into_iter()
            .filter_map(|name| name.into().into_string().ok())
            .filter_map(|name| {
                let name = name.to_lowercase();
                name.strip_prefix(&prefix)
                    .map(|key| config_path(&key.replace(ENVIRONMENT_SEPARATOR, ".")))
            })
            .collect();
        Self { keys }
    }

    /// Whether a variable sets the key at `path` (`&["auth", "mfa_secret_key"]`), or something
    /// below it (a key of the table, an element of the array). `path` is compared as written:
    /// a segment with an upper-case letter is never set by a variable.
    #[must_use]
    pub fn sets(&self, path: &[&str]) -> bool {
        self.keys.iter().any(|set| {
            set.len() >= path.len()
                && set
                    .iter()
                    .zip(path)
                    .all(|(segment, wanted)| matches!(segment, Segment::Key(key) if key == wanted))
        })
    }
}

/// Where config-rs's `source::set_value` puts `key`: its parsed path, or the whole key as one
/// top-level key when it does not parse.
fn config_path(key: &str) -> Vec<Segment> {
    parse_path(key).unwrap_or_else(|| vec![Segment::Key(key.to_owned())])
}

/// config-rs's path grammar (`src/path/parser.rs`): an identifier, then any number of `.ident`
/// and `[integer]`, consuming the whole input.
fn parse_path(mut rest: &str) -> Option<Vec<Segment>> {
    let mut path = vec![Segment::Key(identifier(&mut rest)?)];
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('.') {
            rest = after;
            path.push(Segment::Key(identifier(&mut rest)?));
        } else {
            let (inside, after) = rest.strip_prefix('[')?.split_once(']')?;
            path.push(Segment::Index(subscript(inside)?));
            rest = after;
        }
    }
    Some(path)
}

/// One or more ASCII letters, digits, `_` or `-`, taken from the front of `rest`.
fn identifier(rest: &mut &str) -> Option<String> {
    let length = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        .count();
    if length == 0 {
        return None;
    }
    let (identifier, after) = rest.split_at(length);
    *rest = after;
    Some(identifier.to_owned())
}

/// An optional `-` and one or more ASCII digits, with spaces or tabs around, fitting an `isize`.
fn subscript(inside: &str) -> Option<isize> {
    let number = inside.trim_matches([' ', '\t']);
    let digits = number.strip_prefix('-').unwrap_or(number);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::EnvironmentKeys;

    const KEY: &[&str] = &["auth", "mfa_secret_key"];

    fn keys(names: &[&str]) -> EnvironmentKeys {
        EnvironmentKeys::from_names("ASTER", names.iter().copied())
    }

    /// Every spelling config-rs reads as `auth.mfa_secret_key`.
    #[test]
    fn every_spelling_config_rs_reads_sets_the_key() {
        for name in [
            "ASTER__AUTH__MFA_SECRET_KEY",
            "aster__auth__mfa_secret_key",
            "Aster__Auth__Mfa_Secret_Key",
            "ASTER__auth__MFA_secret_KEY",
            "ASTER__AUTH.MFA_SECRET_KEY",
            "aster__auth.mfa_secret_key",
        ] {
            assert!(keys(&[name]).sets(KEY), "{name}");
        }
    }

    /// Names config-rs does not read as the key.
    #[test]
    fn other_names_do_not_set_the_key() {
        for name in [
            // The prefix needs the separator: config-rs skips these.
            "ASTER_AUTH__MFA_SECRET_KEY",
            "ASTER.AUTH.MFA_SECRET_KEY",
            "ASTERAUTH__MFA_SECRET_KEY",
            "OTHER__AUTH__MFA_SECRET_KEY",
            // Another key.
            "ASTER__AUTH__MFA_SECRET_KEY_OLD",
            "ASTER__AUTH__MASTER_KEY",
            "ASTER__AUTH_MFA_SECRET_KEY",
            // Three underscores: `__` then `_`, so `auth._mfa_secret_key`.
            "ASTER__AUTH___MFA_SECRET_KEY",
            // Only the table.
            "ASTER__AUTH",
        ] {
            assert!(!keys(&[name]).sets(KEY), "{name}");
        }
    }

    /// A variable below a key sets it, as a table: renaming `[old]` must refuse `ASTER__OLD__X`.
    #[test]
    fn a_variable_below_a_table_sets_the_table() {
        let set = keys(&["ASTER__OLD__VALUE"]);
        assert!(set.sets(&["old"]));
        assert!(set.sets(&["old", "value"]));
        assert!(!set.sets(&["ol"]));
        assert!(!set.sets(&["old", "value", "deeper"]));
    }

    /// Unicode lowercasing, as `str::to_lowercase` (config-rs's) does it. A path with a non-ASCII
    /// letter does not parse, so config-rs sets it as one literal top-level key. A name that is not
    /// Unicode is skipped.
    #[test]
    fn lowercasing_literal_keys_and_non_unicode_names() {
        let set = keys(&["ASTER__\u{c9}TAT__KEY"]);
        assert!(!set.sets(&["\u{e9}tat", "key"]));
        assert!(!set.sets(&["\u{e9}tat"]));
        assert!(set.sets(&["\u{e9}tat.key"]));
        // Keys are case-sensitive and variables only set lowercase ones.
        assert!(!keys(&["ASTER__AUTH__MFA_SECRET_KEY"]).sets(&["AUTH", "MFA_SECRET_KEY"]));
        assert!(!keys(&["ASTER__AUTH__KEY"]).sets(&["Auth", "Key"]));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            let invalid = std::ffi::OsString::from_vec(b"ASTER__AUTH__MFA_SECRET_KEY\xff".to_vec());
            assert_eq!(
                EnvironmentKeys::from_names("ASTER", [invalid]),
                EnvironmentKeys::default()
            );
        }
    }

    /// An array subscript sets an element of the key, as config-rs's path parser reads it.
    #[test]
    fn array_subscripts_set_their_array() {
        for name in [
            "ASTER__OLD[0]",
            "ASTER__OLD[ -1 ]",
            "aster__old[0].name",
            "ASTER__OLD[0]__NAME",
            "ASTER__OLD[0][1]",
        ] {
            assert!(keys(&[name]).sets(&["old"]), "{name}");
        }
        assert!(!keys(&["ASTER__OLD[0].NAME"]).sets(&["old", "name"]));
        for name in [
            // Another key.
            "ASTER__OLDER[0]",
            // Not a subscript: one literal key `old[x]`, `old[]` or `old[0`.
            "ASTER__OLD[X]",
            "ASTER__OLD[]",
            "ASTER__OLD[0",
            "ASTER__OLD[0]X",
        ] {
            assert!(!keys(&[name]).sets(&["old"]), "{name}");
        }
    }

    /// An empty segment does not parse either: `a..b` is one literal key.
    #[test]
    fn an_empty_segment_is_a_literal_key() {
        let set = keys(&["ASTER__OLD____VALUE"]);
        assert!(!set.sets(&["old"]));
        assert!(set.sets(&["old..value"]));
    }

    /// The prefix matches in any case too.
    #[test]
    fn the_prefix_is_case_insensitive() {
        let set = EnvironmentKeys::from_names("aster", ["ASTER__AUTH__MFA_SECRET_KEY"]);
        assert!(set.sets(KEY));
    }
}
