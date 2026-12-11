//! Which configuration keys the environment sets, read as config-rs reads it: the one answer to
//! the `env_sets_key` question `generated_secrets::ensure_generated_secrets` and
//! `migrations::migrate_config` ask, and to which variables collide on one key
//! ([`EnvironmentKeys::collisions`]).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;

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
    /// The parsed path of each key the variables set, with the names (as given) of the variables
    /// that set it, sorted.
    keys: BTreeMap<Vec<Segment>, Vec<String>>,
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
        let mut keys = BTreeMap::<Vec<Segment>, Vec<String>>::new();
        for name in names
            .into_iter()
            .filter_map(|name| name.into().into_string().ok())
        {
            let lowercase = name.to_lowercase();
            if let Some(key) = lowercase.strip_prefix(&prefix) {
                let path = config_path(&key.replace(ENVIRONMENT_SEPARATOR, "."));
                keys.entry(path).or_default().push(name);
            }
        }
        for names in keys.values_mut() {
            names.sort_unstable();
            names.dedup();
        }
        Self { keys }
    }

    /// Whether a variable sets the key at `path` (`&["auth", "mfa_secret_key"]`), or something
    /// below it (a key of the table, an element of the array). `path` is compared as written:
    /// a segment with an upper-case letter is never set by a variable.
    #[must_use]
    pub fn sets(&self, path: &[&str]) -> bool {
        self.keys.keys().any(|set| {
            set.len() >= path.len()
                && set
                    .iter()
                    .zip(path)
                    .all(|(segment, wanted)| matches!(segment, Segment::Key(key) if key == wanted))
        })
    }
}

impl EnvironmentKeys {
    /// Every key that more than one variable sets, with those variables: the product refuses to
    /// start while there is one, naming the variables.
    ///
    /// config-rs reads every variable and sets their keys in the order it iterates them (a
    /// `HashMap`), so when two variables set one key, which value wins is effectively random; for
    /// a secret that means a random effective secret. Two variables collide when they set the
    /// same key (`ASTER__AUTH__JWT_SECRET` and `aster__auth.jwt_secret`), or when one sets a key
    /// and another sets something below it (`ASTER__OLD` and `ASTER__OLD__X` or `ASTER__OLD[0]`):
    /// the outcome then depends on the order too. A negative subscript counts from the end of the
    /// array, whose length the names do not tell, so it may land on any element: `old[-1]`
    /// collides with `old[0]` and `old[1]` (but `old[0]` and `old[1]` do not collide, and neither
    /// do `old[-1]` and `old[-2]`). Variables linked this way, directly or through others, form
    /// one collision, reported at its first key in key order (the outermost one for a key and the
    /// keys below it), with every variable in it. Keys are compared as config-rs places them
    /// (see the type documentation), so names that do not parse as a path collide only with the
    /// same literal key. Variable names are not secret, values are never read.
    ///
    /// ```
    /// use aster_forge_config::file::environment::EnvironmentKeys;
    ///
    /// let keys = EnvironmentKeys::from_names(
    ///     "ASTER",
    ///     ["ASTER__AUTH__JWT_SECRET", "aster__auth.jwt_secret", "ASTER__SERVER__PORT"],
    /// );
    /// let collisions: Vec<_> = keys.collisions().collect();
    /// assert_eq!(collisions.len(), 1);
    /// assert_eq!(collisions[0].key().to_string(), "auth.jwt_secret");
    /// assert_eq!(collisions[0].names(), ["ASTER__AUTH__JWT_SECRET", "aster__auth.jwt_secret"]);
    /// assert_eq!(
    ///     collisions[0].to_string(),
    ///     "the environment variables ASTER__AUTH__JWT_SECRET and aster__auth.jwt_secret collide \
    ///      on auth.jwt_secret; keep one"
    /// );
    /// ```
    pub fn collisions(&self) -> impl Iterator<Item = EnvironmentCollision<'_>> {
        // Each key's group, in key order: a group is named by its first key's position, so a key
        // that overlaps earlier keys joins the first of their groups and pulls the others in.
        let mut group: Vec<usize> = Vec::with_capacity(self.keys.len());
        for (index, later) in self.keys.keys().enumerate() {
            let joined: BTreeSet<usize> = self
                .keys
                .keys()
                .zip(&group)
                .filter(|(earlier, _)| may_overlap(earlier, later))
                .map(|(_, earlier_group)| *earlier_group)
                .collect();
            let own = joined.first().copied().unwrap_or(index);
            for earlier_group in &mut group {
                if joined.contains(earlier_group) {
                    *earlier_group = own;
                }
            }
            group.push(own);
        }
        // The first key visited in a group is the one that names it, its outermost key.
        let mut groups: BTreeMap<usize, (&Vec<Segment>, Vec<&str>)> = BTreeMap::new();
        for ((key, names), group) in self.keys.iter().zip(group) {
            groups
                .entry(group)
                .or_insert_with(|| (key, Vec::new()))
                .1
                .extend(names.iter().map(String::as_str));
        }
        groups.into_values().filter_map(|(key, mut names)| {
            (names.len() > 1).then(|| {
                names.sort_unstable();
                EnvironmentCollision {
                    key: EnvironmentKeyPath(key),
                    names,
                }
            })
        })
    }
}

/// Whether config-rs may write `left` and `right` to overlapping places: one is a prefix of the
/// other, segment by segment, where a negative subscript may be any element of its array.
fn may_overlap(left: &[Segment], right: &[Segment]) -> bool {
    left.iter().zip(right).all(|pair| match pair {
        (Segment::Key(left), Segment::Key(right)) => left == right,
        (Segment::Index(left), Segment::Index(right)) => {
            left == right || (*left < 0) != (*right < 0)
        }
        _ => false,
    })
}

/// Variables that set one key, or a key and something below it: see
/// [`EnvironmentKeys::collisions`]. `Display` names the variables and the key, never a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentCollision<'a> {
    key: EnvironmentKeyPath<'a>,
    names: Vec<&'a str>,
}

impl<'a> EnvironmentCollision<'a> {
    /// The outermost key the variables set.
    #[must_use]
    pub const fn key(&self) -> EnvironmentKeyPath<'a> {
        self.key
    }

    /// The variables' names as the environment spells them, sorted; at least two.
    #[must_use]
    pub fn names(&self) -> &[&'a str] {
        &self.names
    }
}

impl fmt::Display for EnvironmentCollision<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (last, first) = self.names.split_last().unwrap_or((&"", &[]));
        write!(
            formatter,
            "the environment variables {} and {last} collide on {}; keep one",
            first.join(", "),
            self.key
        )
    }
}

/// A key as config-rs places it, displayed as its path: `auth.jwt_secret`, `old[0].name`, or a
/// literal top-level key as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvironmentKeyPath<'a>(&'a [Segment]);

impl fmt::Display for EnvironmentKeyPath<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, segment) in self.0.iter().enumerate() {
            match segment {
                Segment::Key(key) if index == 0 => formatter.write_str(key)?,
                Segment::Key(key) => write!(formatter, ".{key}")?,
                Segment::Index(index) => write!(formatter, "[{index}]")?,
            }
        }
        Ok(())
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
mod tests;
