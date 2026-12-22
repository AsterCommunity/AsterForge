//! Text checks that run in `const`, by the same rules as `str::trim`, `char::is_whitespace` and
//! `char::is_control`, plus Unicode format characters (category `Cf`, such as zero-width spaces
//! and bidi controls): what the `from_static` constructors of the bounded text types (here and in
//! `aster_forge_mail`) check when a constant is compiled, and what
//! `aster_forge_config::define_config_registry!` checks of a key.

/// The first scalar value of `bytes` (UTF-8, from a `str`) and the bytes after it, or `None` when
/// `bytes` is empty.
///
/// A `str` holds only complete, valid sequences; a byte that starts none (which no `str` has)
/// reads as U+FFFD and is skipped alone, so the walk always ends.
const fn next_char(bytes: &[u8]) -> Option<(char, &[u8])> {
    const fn tail(byte: u8) -> u32 {
        (byte & 0x3f) as u32
    }
    let (scalar, rest) = match bytes {
        [] => return None,
        [lead @ 0x00..=0x7f, rest @ ..] => (*lead as u32, rest),
        [lead @ 0xc0..=0xdf, first, rest @ ..] => {
            ((((*lead & 0x1f) as u32) << 6) | tail(*first), rest)
        }
        [lead @ 0xe0..=0xef, first, second, rest @ ..] => (
            (((*lead & 0x0f) as u32) << 12) | (tail(*first) << 6) | tail(*second),
            rest,
        ),
        [lead @ 0xf0..=0xf7, first, second, third, rest @ ..] => (
            (((*lead & 0x07) as u32) << 18)
                | (tail(*first) << 12)
                | (tail(*second) << 6)
                | tail(*third),
            rest,
        ),
        [_, rest @ ..] => (char::REPLACEMENT_CHARACTER as u32, rest),
    };
    match char::from_u32(scalar) {
        Some(character) => Some((character, rest)),
        None => Some((char::REPLACEMENT_CHARACTER, rest)),
    }
}

/// `char::is_control`, in `const`: the general category `Cc`.
const fn is_control(character: char) -> bool {
    matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// Unicode format characters (general category `Cf`), in `const`: invisible characters such as
/// zero-width spaces, bidi controls and the soft hyphen. The ranges match `unicode-properties`
/// 0.1.5, which the email parser uses, so every entry path rejects the same set.
pub(crate) const fn is_format_char(character: char) -> bool {
    matches!(
        character,
        '\u{ad}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

/// Whether `text` is unchanged by `str::trim`: it neither starts nor ends with whitespace.
#[must_use]
pub const fn is_trimmed(text: &str) -> bool {
    let mut rest = text.as_bytes();
    let mut last = None;
    while let Some((character, tail)) = next_char(rest) {
        if last.is_none() && character.is_whitespace() {
            return false;
        }
        last = Some(character);
        rest = tail;
    }
    match last {
        Some(character) => !character.is_whitespace(),
        None => true,
    }
}

/// Whether `str::trim` leaves nothing of `text`: it is empty or only whitespace.
#[must_use]
pub const fn is_blank(text: &str) -> bool {
    let mut rest = text.as_bytes();
    while let Some((character, tail)) = next_char(rest) {
        if !character.is_whitespace() {
            return false;
        }
        rest = tail;
    }
    true
}

/// Whether `text` holds a whitespace character (`char::is_whitespace`).
#[must_use]
pub(crate) const fn has_whitespace(text: &str) -> bool {
    let mut rest = text.as_bytes();
    while let Some((character, tail)) = next_char(rest) {
        if character.is_whitespace() {
            return true;
        }
        rest = tail;
    }
    false
}

/// Whether `text` holds a control character (`char::is_control`).
#[must_use]
pub(crate) const fn has_control(text: &str) -> bool {
    let mut rest = text.as_bytes();
    while let Some((character, tail)) = next_char(rest) {
        if is_control(character) {
            return true;
        }
        rest = tail;
    }
    false
}

/// Whether `text` holds a format character (`is_format_char`).
#[must_use]
pub(crate) const fn has_format_char(text: &str) -> bool {
    let mut rest = text.as_bytes();
    while let Some((character, tail)) = next_char(rest) {
        if is_format_char(character) {
            return true;
        }
        rest = tail;
    }
    false
}

#[cfg(test)]
mod tests;
