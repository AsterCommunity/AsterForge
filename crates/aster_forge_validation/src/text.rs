//! Text checks that run in `const`, by the same rules as `str::trim`, `char::is_whitespace` and
//! `char::is_control`: what the `from_static` constructors of the bounded text types (here and in
//! `aster_forge_mail`) check when a constant is compiled, and what
//! `aster_forge_config::define_config_registry!` checks of a key.

/// The scalar value that starts at `index` of `bytes` (UTF-8, from a `str`) and its width in
/// bytes.
const fn decode(bytes: &[u8], index: usize) -> (char, usize) {
    let lead = bytes[index] as u32;
    let (width, mut scalar) = match lead {
        0x00..=0x7f => (1, lead),
        0xc0..=0xdf => (2, lead & 0x1f),
        0xe0..=0xef => (3, lead & 0x0f),
        _ => (4, lead & 0x07),
    };
    let mut continuation = 1;
    while continuation < width {
        scalar = (scalar << 6) | (bytes[index + continuation] as u32 & 0x3f);
        continuation += 1;
    }
    match char::from_u32(scalar) {
        Some(character) => (character, width),
        None => (char::REPLACEMENT_CHARACTER, width),
    }
}

/// `char::is_control`, in `const`: the general category `Cc`.
const fn is_control(character: char) -> bool {
    matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// Whether `text` is unchanged by `str::trim`: it neither starts nor ends with whitespace.
#[must_use]
pub const fn is_trimmed(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut last = None;
    while index < bytes.len() {
        let (character, width) = decode(bytes, index);
        if index == 0 && character.is_whitespace() {
            return false;
        }
        last = Some(character);
        index += width;
    }
    match last {
        Some(character) => !character.is_whitespace(),
        None => true,
    }
}

/// Whether `str::trim` leaves nothing of `text`: it is empty or only whitespace.
#[must_use]
pub const fn is_blank(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let (character, width) = decode(bytes, index);
        if !character.is_whitespace() {
            return false;
        }
        index += width;
    }
    true
}

/// Whether `text` holds a whitespace character (`char::is_whitespace`).
#[must_use]
pub(crate) const fn has_whitespace(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let (character, width) = decode(bytes, index);
        if character.is_whitespace() {
            return true;
        }
        index += width;
    }
    false
}

/// Whether `text` holds a control character (`char::is_control`).
#[must_use]
pub(crate) const fn has_control(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let (character, width) = decode(bytes, index);
        if is_control(character) {
            return true;
        }
        index += width;
    }
    false
}

#[cfg(test)]
mod tests;
