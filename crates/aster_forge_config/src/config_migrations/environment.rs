//! Which configuration keys the environment sets, read as config-rs reads it.

use std::collections::BTreeSet;
use std::ffi::OsString;

/// The separator between the prefix and the key's segments in an environment variable's name, as
/// products pass it to config-rs (`Environment::with_prefix(prefix).separator("__")`).
pub const ENVIRONMENT_SEPARATOR: &str = "__";

/// The configuration keys a set of environment variables sets through config-rs's
/// `Environment::with_prefix(prefix).separator("__")` source, for [`super::migrate_config`]'s
/// `env_sets_key`: `|path| keys.sets(path)`.
///
/// It matches names exactly as config-rs 0.15 does (`Environment::collect` in `src/env.rs`, with
/// the defaults products keep: no separate prefix separator, no kept prefix, empty values not
/// ignored, no case conversion):
///
/// - a name that is not valid Unicode is skipped;
/// - the whole name is lowercased (Unicode lowercase), so case does not matter anywhere;
/// - it must start with the lowercased `<prefix>__`, which is removed;
/// - every `__` in the rest, left to right, becomes `.`, and a `.` already in the name stays one,
///   so `ASTER__AUTH__MFA_SECRET_KEY`, `aster__auth.mfa_secret_key` and
///   `Aster__Auth__Mfa_Secret_Key` all set `auth.mfa_secret_key`;
/// - the value does not matter: an empty value sets the key too.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvironmentKeys {
    /// Lowercased dotted keys.
    keys: BTreeSet<String>,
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
                    .map(|key| key.replace(ENVIRONMENT_SEPARATOR, "."))
            })
            .collect();
        Self { keys }
    }

    /// Whether a variable sets the key at `path` (`&["auth", "mfa_secret_key"]`), or a key below
    /// it (`path` is a table).
    #[must_use]
    pub fn sets(&self, path: &[&str]) -> bool {
        let key = path.join(".").to_lowercase();
        let below = format!("{key}.");
        self.keys
            .iter()
            .any(|set| *set == key || set.starts_with(&below))
    }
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

    /// Unicode lowercasing, as `str::to_lowercase` (config-rs's) does it; a name that is not
    /// Unicode is skipped.
    #[test]
    fn lowercasing_and_non_unicode_names() {
        assert!(keys(&["ASTER__\u{c9}TAT__KEY"]).sets(&["\u{e9}tat", "key"]));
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

    /// The prefix matches in any case too.
    #[test]
    fn the_prefix_is_case_insensitive() {
        let set = EnvironmentKeys::from_names("aster", ["ASTER__AUTH__MFA_SECRET_KEY"]);
        assert!(set.sets(KEY));
    }
}
