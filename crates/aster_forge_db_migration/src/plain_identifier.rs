//! The one check of the table and column names Forge's product migration helpers
//! (`ByteExactColumns`, `NameKeyColumns`) take from a product. `aster_forge_auth` keeps its own
//! copy until #514.

/// The longest name accepted: `PostgreSQL`'s identifier limit in bytes (`MySQL`'s is 64).
const NAME_MAX_LEN: usize = 63;

/// ASCII letters, digits and underscores, not starting with a digit, 1 to 63 bytes: a name every
/// backend accepts quoted or not, which nothing can break out of.
pub(crate) fn is_plain_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() <= NAME_MAX_LEN
        && bytes.first().is_some_and(|first| !first.is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}
