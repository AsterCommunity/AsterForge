//! The one check of the table, column and index names Forge's migration helpers take from their
//! caller (#514): `ByteExactColumns`, `NameKeyColumns`, the index and search helpers, and a
//! domain crate's own import (its extra rules come on top, never as a second check).

/// The longest name accepted: `PostgreSQL`'s identifier limit in bytes (`MySQL`'s is 64).
const NAME_MAX_LEN: usize = 63;

/// Whether `name` is a plain identifier: ASCII letters, digits and underscores, not starting
/// with a digit, 1 to 63 bytes. It checks the characters and the length only: nothing can break
/// out of such a name, and unquoted it never reads as a number, but it may be a reserved word
/// (`select`), which a backend accepts only quoted. A helper that writes it unquoted fails on
/// such a name with the backend's syntax error, never with a changed statement. A rule of its
/// own (lowercase only) is checked next to this one:
/// `is_plain_identifier(name) && !name.bytes().any(|b| b.is_ascii_uppercase())`.
///
/// ```
/// use aster_forge_db_migration::is_plain_identifier;
///
/// assert!(is_plain_identifier("idx_files_name"));
/// assert!(!is_plain_identifier("1files"));
/// assert!(!is_plain_identifier("files; DROP TABLE users"));
/// assert!(!is_plain_identifier(&"a".repeat(64)));
/// ```
#[must_use]
pub fn is_plain_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() <= NAME_MAX_LEN
        && bytes.first().is_some_and(|first| !first.is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}
