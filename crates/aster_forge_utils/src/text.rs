//! [`FreeText`]: operator text (an error message, a progress line, a display name, a provider's
//! snapshot of a name) as a store writes it to a free-text column, on every backend (#713).
//!
//! Two things make free text fail a write that its content should never fail:
//!
//! - **NUL.** `PostgreSQL` refuses `\0` in `text` and `varchar` (`22021`), while `MySQL` and
//!   `SQLite` store it. Text from errors, files, providers or users can carry it. [`FreeText`]
//!   replaces each NUL with U+FFFD, the replacement character, on every backend, so one value reads
//!   the same everywhere; it never refuses.
//! - **Length.** A `varchar(n)` holds `n` characters on `MySQL` and `PostgreSQL` (`SQLite` does
//!   not enforce it); a `MySQL` `text` holds 65,535 **bytes** and `mediumtext` 16 MiB, and strict
//!   mode refuses a longer value instead of cutting it. [`FreeText::chars`] and
//!   [`FreeText::bytes`] cut to the column's limit, at a character boundary.
//!
//! [`FreeText::original_len`] reports whether either changed the text, for a store that records
//! it (an audit record's truncation metadata). Compared columns (keys, codes a query filters on)
//! are not free text: refuse a bad value at the store's boundary instead of changing it.

/// Operator text ready for a free-text column: no NUL (each replaced by U+FFFD), and within the
/// column's limit, cut at a character boundary. See the [module documentation](self).
///
/// ```
/// use aster_forge_utils::text::FreeText;
///
/// assert_eq!(FreeText::chars("disk\0full", 64).as_str(), "disk\u{FFFD}full");
/// assert_eq!(FreeText::chars("ééé", 2).as_str(), "éé");
/// // A MySQL `text`: at most 65,535 bytes, never half a character.
/// assert_eq!(FreeText::bytes("éé", 3).as_str(), "é");
/// // What changed: the original length, in the limit's unit (characters here).
/// assert_eq!(FreeText::chars("ééé", 2).original_len(), Some(3));
/// assert_eq!(FreeText::chars("ok", 2).original_len(), None);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FreeText {
    text: String,
    /// The original length in the limit's unit, when NUL was replaced or the text was cut.
    original_len: Option<usize>,
}

impl FreeText {
    /// `text` for a column bounded in characters (`varchar(max_chars)`): at most `max_chars`
    /// characters, counted after NUL was replaced. [`Self::original_len`] counts characters.
    #[must_use]
    pub fn chars(text: &str, max_chars: usize) -> Self {
        let kept: String = text.chars().map(without_nul).take(max_chars).collect();
        let changed = kept.len() != text.len() || text.contains('\0');
        Self {
            original_len: changed.then(|| text.chars().count()),
            text: kept,
        }
    }

    /// `text` for a column bounded in bytes (a `MySQL` `text` or `mediumtext`): at most
    /// `max_bytes` bytes of UTF-8, counted after NUL was replaced (U+FFFD takes three).
    /// [`Self::original_len`] counts bytes.
    #[must_use]
    pub fn bytes(text: &str, max_bytes: usize) -> Self {
        let mut used: usize = 0;
        let kept: String = text
            .chars()
            .map(without_nul)
            .take_while(|character| {
                used = used.saturating_add(character.len_utf8());
                used <= max_bytes
            })
            .collect();
        let changed = kept.len() != text.len() || text.contains('\0');
        Self {
            original_len: changed.then_some(text.len()),
            text: kept,
        }
    }

    /// The text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The text, owned.
    #[must_use]
    pub fn into_string(self) -> String {
        self.text
    }

    /// The original text's length, in characters ([`Self::chars`]) or bytes ([`Self::bytes`]),
    /// when NUL was replaced or the text was cut; `None` when the text is stored as it was given.
    #[must_use]
    pub const fn original_len(&self) -> Option<usize> {
        self.original_len
    }
}

impl From<FreeText> for String {
    fn from(text: FreeText) -> Self {
        text.text
    }
}

impl AsRef<str> for FreeText {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

/// NUL as U+FFFD, every other character as it is.
const fn without_nul(character: char) -> char {
    if character == '\0' {
        char::REPLACEMENT_CHARACTER
    } else {
        character
    }
}

#[cfg(test)]
mod tests;
