//! File and folder name validation helpers.
//!
//! This module validates names against cross-platform filesystem constraints, normalizes Unicode to
//! NFC, and generates collision-copy names that respect byte limits. It also includes blob-key
//! sharding helpers used when mapping logical file identifiers to storage paths.

use crate::{Result, ValidationError, ValidationErrorKind};

const NAME_FIELD: &str = "name";
const BLOB_KEY_FIELD: &str = "blob key";

/// Maximum filename length in UTF-8 bytes.
///
/// This is intentionally byte-based rather than scalar-count-based. It is more
/// conservative than NTFS/APFS "255 characters" and remains compatible with the
/// common ext4 255-byte component limit.
pub const MAX_FILENAME_LEN: usize = 255;
const COPY_FALLBACK_STEM: &str = "copy";

const FORBIDDEN_CHARS: &[char] = &['/', '\\', '\0', ':', '*', '?', '"', '<', '>', '|'];

const WINDOWS_RESERVED_BASENAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Parsed pieces of a filename used when generating copy names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyNameTemplate {
    /// Base filename without the extension and generated copy suffix.
    pub base_name: String,
    /// Extension including the leading dot, when the name has one.
    pub ext: Option<String>,
    /// Copy number inferred from the input name.
    pub next_copy_number: u32,
}

/// Normalizes a name to Unicode NFC, with the crate's one normalizer (the name key's).
#[must_use]
pub fn normalize_name(name: &str) -> String {
    crate::unicode::nfc(name).into_owned()
}

/// Normalizes a file or folder name and validates the normalized result.
///
/// # Errors
///
/// Returns an error when the normalized name violates the shared cross-platform filename rules.
pub fn normalize_validate_name(name: &str) -> Result<String> {
    let normalized = normalize_name(name);
    validate_normalized_name(&normalized)?;
    Ok(normalized)
}

/// Validates a file or folder name after Unicode normalization.
///
/// # Errors
///
/// Returns an error for empty or overlong names, dot components, reserved Windows device names,
/// forbidden, control or invisible formatting characters, surrounding whitespace, or a trailing
/// dot.
pub fn validate_name(name: &str) -> Result<()> {
    let normalized = normalize_name(name);
    validate_normalized_name(&normalized)
}

fn validate_normalized_name(name: &str) -> Result<()> {
    let error = |kind, message: &'static str| Err(ValidationError::new(kind, NAME_FIELD, message));
    if name.is_empty() {
        return error(ValidationErrorKind::Empty, "name cannot be empty");
    }
    if name.len() > MAX_FILENAME_LEN {
        return Err(ValidationError::new(
            ValidationErrorKind::TooLong,
            NAME_FIELD,
            format!("name too long (max {MAX_FILENAME_LEN} bytes)"),
        ));
    }
    if name == "." || name == ".." {
        return error(
            ValidationErrorKind::ReservedName,
            "name cannot be a dot path component",
        );
    }
    if is_windows_reserved_name(name) {
        return error(
            ValidationErrorKind::ReservedName,
            "name cannot use a Windows reserved device name",
        );
    }
    if name.chars().any(|c| FORBIDDEN_CHARS.contains(&c)) {
        return error(
            ValidationErrorKind::ForbiddenChar,
            "name contains a forbidden character",
        );
    }
    if name.chars().any(|c| c.is_ascii_control()) {
        return error(
            ValidationErrorKind::ControlChar,
            "name contains control characters",
        );
    }
    if crate::text::has_format_char(name) {
        return error(
            ValidationErrorKind::ForbiddenChar,
            "name contains formatting characters",
        );
    }
    if name != name.trim() || name.ends_with('.') {
        return error(
            ValidationErrorKind::Malformed,
            "name cannot start/end with spaces or end with a dot",
        );
    }
    Ok(())
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    WINDOWS_RESERVED_BASENAMES.contains(&upper.as_str())
}

/// Builds a two-level sharded storage path from a blob key.
///
/// The key must be long enough to supply the two shard segments and must be an ASCII storage token,
/// not a path supplied by a caller. This keeps the helper from panicking on short or non-UTF-8
/// boundary inputs and prevents accidental nested paths from bypassing the intended sharding
/// layout.
///
/// # Errors
///
/// Returns an error when `blob_key` has fewer than four ASCII bytes, is non-ASCII, contains a
/// control character, or contains a path separator.
pub fn storage_path_from_blob_key(blob_key: &str) -> Result<String> {
    let [first, second, third, fourth] = validate_blob_key_for_storage_path(blob_key)?;

    Ok(format!("{first}{second}/{third}{fourth}/{blob_key}"))
}

/// Validates `blob_key` and returns its first four characters, the two shard directories.
fn validate_blob_key_for_storage_path(blob_key: &str) -> Result<[char; 4]> {
    let error = |kind, message| Err(ValidationError::new(kind, BLOB_KEY_FIELD, message));
    let &[first, second, third, fourth, ..] = blob_key.as_bytes() else {
        return error(
            ValidationErrorKind::TooShort,
            "blob key must contain at least 4 ASCII characters",
        );
    };
    if !blob_key.is_ascii() {
        return error(
            ValidationErrorKind::NonAscii,
            "blob key must be an ASCII token without path separators",
        );
    }
    if blob_key.bytes().any(|byte| byte.is_ascii_control()) {
        return error(
            ValidationErrorKind::ControlChar,
            "blob key must be an ASCII token without path separators",
        );
    }
    if blob_key
        .bytes()
        .any(|byte| matches!(byte, b'/' | b'\\' | b':'))
    {
        return error(
            ValidationErrorKind::ForbiddenChar,
            "blob key creates an unsafe path component",
        );
    }
    if [first, second] == *b".." || [third, fourth] == *b".." {
        return error(
            ValidationErrorKind::ReservedName,
            "blob key creates an unsafe path component",
        );
    }
    // The key is ASCII (checked above), so each byte is its character.
    Ok([first, second, third, fourth].map(char::from))
}

/// Parses a name into the template used to generate copy names.
///
/// A stem ending in `" (<digits>)"` continues that sequence: the digits are parsed as a base-10
/// `u32`, so leading zeros are canonicalized away (`file (007)` continues at `file (8)`). A
/// suffix that is not a decimal `u32`, or a number whose successor overflows `u32`, starts a
/// fresh `(1)` layer on top of the whole stem.
#[must_use]
pub fn copy_name_template(name: &str) -> CopyNameTemplate {
    // The extension keeps its dot; a leading dot starts a name, not an extension.
    let (stem, ext) = match name.rfind('.').and_then(|dot| name.split_at_checked(dot)) {
        Some((stem, ext)) if !stem.is_empty() => (stem, Some(ext.to_string())),
        _ => (name, None),
    };

    let (base_name, next_copy_number) =
        if let Some((before_paren, after_paren)) = stem.rsplit_once(" (") {
            if let Some(num_str) = after_paren.strip_suffix(')') {
                if let Ok(n) = num_str.parse::<u32>() {
                    match n.checked_add(1) {
                        Some(next) => (before_paren.to_string(), next),
                        // The copy-number space is exhausted. Keep the full stem and start a
                        // fresh " (1)" layer on top of it, exactly like the unparseable-suffix
                        // branches: falling back to "file (1)" would produce a name that very
                        // likely already exists and could be overwritten by one-shot callers.
                        None => (stem.to_string(), 1),
                    }
                } else {
                    (stem.to_string(), 1)
                }
            } else {
                (stem.to_string(), 1)
            }
        } else {
            (stem.to_string(), 1)
        };

    CopyNameTemplate {
        base_name,
        ext,
        next_copy_number,
    }
}

/// Formats a copy name using the default filename length limit.
#[must_use]
pub fn format_copy_name(template: &CopyNameTemplate, copy_number: u32) -> String {
    format_copy_name_with_limit(template, copy_number, MAX_FILENAME_LEN)
}

/// Formats a copy name while keeping the result within `max_len` UTF-8 bytes.
#[must_use]
pub fn format_copy_name_with_limit(
    template: &CopyNameTemplate,
    copy_number: u32,
    max_len: usize,
) -> String {
    let suffix = format!(" ({copy_number})");
    let ext = template.ext.as_deref().unwrap_or("");
    let ext = bounded_copy_extension(ext, suffix.len(), max_len);
    let max_base_len = max_len
        .saturating_sub(suffix.len())
        .saturating_sub(ext.len());
    let mut base = utf8_prefix(&template.base_name, max_base_len).to_owned();
    if base.is_empty() {
        utf8_prefix(COPY_FALLBACK_STEM, max_base_len).clone_into(&mut base);
    }

    format!("{base}{suffix}{ext}")
}

/// The longest prefix of `value` of at most `max_len` bytes that ends on a character boundary.
fn utf8_prefix(value: &str, max_len: usize) -> &str {
    // `floor_char_boundary` returns a boundary within `value`, so the split always succeeds.
    value
        .split_at_checked(value.floor_char_boundary(max_len))
        .map_or("", |(prefix, _)| prefix)
}

fn bounded_copy_extension(ext: &str, suffix_len: usize, max_len: usize) -> String {
    if ext.is_empty() {
        return String::new();
    }

    let max_ext_len = max_len
        .saturating_sub(COPY_FALLBACK_STEM.len())
        .saturating_sub(suffix_len);
    if max_ext_len < 2 {
        return String::new();
    }

    let mut candidate = utf8_prefix(ext, max_ext_len).to_owned();
    while candidate.ends_with('.') || candidate.ends_with(' ') {
        candidate.pop();
    }
    if candidate.len() < 2 || !candidate.starts_with('.') {
        String::new()
    } else {
        candidate
    }
}

/// Returns the next copy name for a file or folder.
#[must_use]
pub fn next_copy_name(name: &str) -> String {
    let template = copy_name_template(name);
    format_copy_name(&template, template.next_copy_number)
}

#[cfg(test)]
mod tests;
