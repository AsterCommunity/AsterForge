//! Case-insensitive usernames: one parser, a product-chosen policy, and a
//! canonical key.
//!
//! A [`Username`](crate::username::Username) exists only through
//! [`UsernamePolicy::parse`](crate::username::UsernamePolicy::parse) (or the
//! derivation helpers built on it) and holds one value: trimmed,
//! policy-checked and ASCII-lowercased. That value is stored, shown, looked
//! up, kept unique and used for login backoff buckets and credential
//! checks; there is no separate display form, so products show usernames
//! in lowercase, as stored. Policies are ASCII-only, so folding is plain
//! ASCII lowercasing, identical on every database backend when the value is
//! stored in a binary-collated column.

use crate::{Result, ValidationError, ValidationErrorKind, check_input_len};

const FIELD: &str = "username";

/// The longest username any [`UsernamePolicy`] allows, in characters: every
/// [`Username`] fits a 64-character column.
pub const MAX_USERNAME_LEN: usize = 64;

/// Lengths and characters a product allows in usernames. ASCII letters and
/// digits are always allowed; `extra` adds ASCII punctuation such as `_` and
/// `-`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsernamePolicy {
    min_len: usize,
    max_len: usize,
    extra: &'static str,
}

impl UsernamePolicy {
    /// 4 to 16 characters of ASCII letters, digits, `_` and `-`: the rule
    /// both Aster products share.
    pub const ASCII_4_TO_16: Self = Self::new(4, 16, "-_");

    /// A policy of `min_len..=max_len` characters from ASCII letters, digits
    /// and `extra`.
    ///
    /// ```
    /// use aster_forge_validation::username::UsernamePolicy;
    /// const HANDLES: UsernamePolicy = UsernamePolicy::new(3, 32, "_.");
    /// const LONGEST: UsernamePolicy = UsernamePolicy::new(4, 64, "-");
    /// ```
    ///
    /// An invalid policy in a `const` fails compilation:
    ///
    /// ```compile_fail
    /// use aster_forge_validation::username::UsernamePolicy;
    /// const BAD: UsernamePolicy = UsernamePolicy::new(4, 16, "é");
    /// ```
    ///
    /// ```compile_fail,E0080
    /// use aster_forge_validation::username::UsernamePolicy;
    /// const RESERVED: UsernamePolicy = UsernamePolicy::new(4, 16, "-~");
    /// ```
    ///
    /// ```compile_fail,E0080
    /// use aster_forge_validation::username::UsernamePolicy;
    /// const TOO_LONG: UsernamePolicy = UsernamePolicy::new(4, 65, "-");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when `min_len` is zero, `min_len > max_len`, `max_len` is over
    /// [`MAX_USERNAME_LEN`], or `extra` holds anything but ASCII punctuation
    /// other than `@` (which marks an email address) and `~` (which marks the
    /// released name of a deleted account); in a `const` item that is a
    /// compile error.
    #[must_use]
    pub const fn new(min_len: usize, max_len: usize, extra: &'static str) -> Self {
        assert!(
            min_len >= 1 && min_len <= max_len,
            "username policy needs 1 <= min_len <= max_len"
        );
        assert!(
            max_len <= MAX_USERNAME_LEN,
            "username policy needs max_len <= MAX_USERNAME_LEN"
        );
        let bytes = extra.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            assert!(
                bytes[index].is_ascii_punctuation() && bytes[index] != b'@' && bytes[index] != b'~',
                "username policy extras must be ASCII punctuation other than '@' and '~'"
            );
            index += 1;
        }
        Self {
            min_len,
            max_len,
            extra,
        }
    }

    /// Fewest characters.
    #[must_use]
    pub const fn min_len(&self) -> usize {
        self.min_len
    }

    /// Most characters.
    #[must_use]
    pub const fn max_len(&self) -> usize {
        self.max_len
    }

    fn allows(&self, byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || self.extra.as_bytes().contains(&byte)
    }

    /// Parses submitted text: refuses input over [`MAX_INPUT_BYTES`](crate::MAX_INPUT_BYTES) without
    /// reading it, rejects control characters, trims surrounding whitespace,
    /// then applies the length and character rules.
    ///
    /// # Errors
    ///
    /// Returns a [`ValidationError`] for the `username` field: `ControlChar`,
    /// `Empty`, `TooShort`, `TooLong`, `NonAscii` or `ForbiddenChar`. The
    /// error never contains the input.
    pub fn parse(&self, input: &str) -> Result<Username> {
        check_input_len(FIELD, input)?;
        if input.chars().any(char::is_control) {
            return Err(error(
                ValidationErrorKind::ControlChar,
                "username must not contain control characters",
            ));
        }
        let display = input.trim();
        if display.is_empty() {
            return Err(error(ValidationErrorKind::Empty, "username is required"));
        }
        if !display.is_ascii() {
            return Err(error(
                ValidationErrorKind::NonAscii,
                "username may only contain ASCII characters",
            ));
        }
        if display.len() < self.min_len {
            return Err(error(
                ValidationErrorKind::TooShort,
                format!("username must be at least {} characters", self.min_len),
            ));
        }
        if display.len() > self.max_len {
            return Err(error(
                ValidationErrorKind::TooLong,
                format!("username must be at most {} characters", self.max_len),
            ));
        }
        if !display.bytes().all(|byte| self.allows(byte)) {
            return Err(error(
                ValidationErrorKind::ForbiddenChar,
                "username contains a character that is not allowed",
            ));
        }
        Ok(Username(display.to_ascii_lowercase()))
    }

    /// Derives a username from a hint such as a provider's preferred username
    /// or an email's local part: lowercases, keeps allowed characters, turns
    /// `.` and spaces into the policy's first extra character (dropped when
    /// it has none), trims extras from both ends and cuts to the maximum
    /// length. `None` when fewer than the minimum characters remain, or the
    /// hint is over [`MAX_INPUT_BYTES`](crate::MAX_INPUT_BYTES).
    #[must_use]
    pub fn derive(&self, hint: &str) -> Option<Username> {
        check_input_len(FIELD, hint).ok()?;
        let separator = self.extra.as_bytes().first().copied();
        let mapped: String = hint
            .bytes()
            .filter_map(|byte| {
                let byte = byte.to_ascii_lowercase();
                if byte.is_ascii() && self.allows(byte) {
                    Some(char::from(byte))
                } else if matches!(byte, b'.' | b' ') {
                    separator.map(char::from)
                } else {
                    None
                }
            })
            .collect();
        let cut = |value: &str| -> String {
            value
                .trim_matches(|c: char| c.is_ascii_punctuation())
                .to_string()
        };
        let mut base = cut(&mapped);
        if base.len() > self.max_len {
            base.truncate(self.max_len);
            base = cut(&base);
        }
        self.parse(&base).ok()
    }

    /// `base` with `suffix` appended after the policy's first extra
    /// character (or directly), the base cut so the result fits the maximum
    /// length: the candidate to try when `base` is taken. `None` when not
    /// even one character of `base` fits beside the suffix, or the result is
    /// not a valid username.
    #[must_use]
    pub fn with_suffix(&self, base: &Username, suffix: &str) -> Option<Username> {
        let separator = self
            .extra
            .chars()
            .next()
            .map_or_else(String::new, String::from);
        let stem_max = self
            .max_len
            .checked_sub(suffix.len() + separator.len())
            .filter(|&room| room > 0)?;
        let base = base.as_str();
        let stem = match base.get(..stem_max) {
            // Cut to fit (usernames are ASCII, so every index is a boundary). Drop punctuation
            // the cut left next to the separator (`alicesmith-` + `-x7k2`), unless nothing else
            // remains (`____`).
            Some(cut) if cut.len() < base.len() => {
                let trimmed = cut.trim_end_matches(|c: char| c.is_ascii_punctuation());
                if trimmed.is_empty() { cut } else { trimmed }
            }
            // The base fits whole and is kept as it is (`alice_` + `-1`).
            _ => base,
        };
        self.parse(&format!("{stem}{separator}{suffix}")).ok()
    }
}

fn error(
    kind: ValidationErrorKind,
    message: impl Into<std::borrow::Cow<'static, str>>,
) -> ValidationError {
    ValidationError::new(kind, FIELD, message)
}

/// A username that passed a [`UsernamePolicy`]: trimmed, checked and
/// ASCII-lowercased. `Alice`, `ALICE` and `alice` parse to the same
/// `Username`, whose value is `alice`. It is the one form a product stores,
/// shows, looks accounts up by, keeps unique (a binary-collated unique
/// index), and keys login backoff on.
///
/// # Adopting it in a product with existing usernames
///
/// One migration, in place: the product keeps its `username` column and
/// only ever writes `Username` values to it. The product's migration calls
/// `aster_forge_auth::migrations::CanonicalColumns` (feature `migrations`),
/// which in order:
///
/// 1. Before any change, parses every stored username with the product's
///    policy and refuses, with an operator report listing every value that
///    does not parse and every group that shares a canonical value; it never
///    renames automatically.
/// 2. On `MySQL`, makes the column and its unique index byte-exact
///    (`utf8mb4_0900_bin`; `utf8mb4_bin` pads and so ignores trailing
///    spaces), after checking the catalog so a rerun changes nothing. This is
///    the only non-transactional step, so it runs only after step 1 passed.
/// 3. Rewrites every row whose stored value is not its `Username` value, in
///    one transaction that holds writers off.
///
/// Under Forge's rolling-deploy policy (before a product's first stable
/// release, a release may require upgrading all instances together and says
/// so in its release notes), the adoption release is such a release: an older
/// instance would look mixed-case input up against lowercased rows, and could
/// insert mixed-case usernames meanwhile.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Username(String);

impl Username {
    /// The username.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The username as an owned string.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}
