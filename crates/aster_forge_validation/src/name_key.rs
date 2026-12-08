//! Case- and form-insensitive name keys (feature `name-key`): one rule for names that must be
//! unique regardless of case and Unicode form, the same on `SQLite`, `PostgreSQL` and `MySQL`,
//! with no database collation involved.
//!
//! A product stores the name as the user wrote it and, next to it, the 16-byte [`NameKey`] of
//! its [`FoldedName`], in a 16-byte binary column (`aster_forge_db_migration::ddl::name_key`)
//! that takes the name's place in the unique index. A lookup goes by key and confirms with
//! [`FoldedName::matches`]:
//!
//! ```
//! use aster_forge_validation::name_key::FoldedName;
//!
//! let wanted = FoldedName::new("Straße.txt");
//! let key = wanted.key(); // `WHERE name_key = ?` with this value
//! // ... then keep the candidate rows whose stored name `wanted` matches:
//! assert!(wanted.matches("STRASSE.TXT"));
//! assert!(!wanted.matches("strasse.txt.bak"));
//! assert_eq!(FoldedName::new("STRASSE.TXT").key(), key);
//! ```
//!
//! # The rule
//!
//! Two names are the same name when Unicode's canonical caseless match (Unicode 3.13, D145)
//! says so, with one addition for Windows. The folded form is
//!
//! 1. NFD (canonical decomposition), which full case folding needs first (U+0345 COMBINING
//!    GREEK YPOGEGRAMMENI folds to a spacing iota, which changes the order of marks);
//! 2. Unicode full case folding (`CaseFolding.txt`, statuses C and F, not the Turkic T): `ß`
//!    and `ẞ` fold to `ss`, `ﬁ` to `fi`, final sigma `ς` to `σ`, `İ` to `i` and U+0307;
//! 3. dotless `ı` (U+0131) mapped to `i`. Windows (NTFS) compares names upper-cased, and the
//!    upper case of `ı` is `I`, so Windows treats `ı`, `i` and `I` as one name; Unicode's
//!    default folding leaves `ı` alone, which would be looser than Windows;
//! 4. NFC. Folding can leave a string unnormalized: lowercase `ΐ` (U+0390) folds to
//!    `ι` U+0308 U+0301, while uppercase `Ϊ́` (U+03AA U+0301) folds to `ϊ` U+0301, the same
//!    text in another form. Without this step the two would get different keys.
//!
//! Canonically equivalent names (NFC against NFD, `K` KELVIN SIGN against `K`) always share a
//! key. The rule is stricter than clients, never looser: `straße` and `strasse` are one name,
//! which Windows does not think, so a product may refuse a pair a client allows, but it never
//! stores two names a client considers the same.
//!
//! # The key
//!
//! The key is the first 16 bytes of the SHA-256 of the fixed tag
//! `com.astercosm.forge.name_key/v1` followed by the folded name as one length-framed field
//! (`aster_forge_crypto::Sha256Hasher`, whose rule for persisted digests this follows). A
//! fixed-size key keeps the unique index small; storage grows by 16 bytes per row.
//!
//! A collision can only make two different names count as one and refuse the second: the
//! lookup confirms the folded names, so it never returns the wrong row. With 10^6 names in one
//! scope the chance of any collision is about 10^-27; finding one pair takes about 2^64 work
//! and only affects the scope of whoever found it.
//!
//! # Stability
//!
//! The keys are stored, so the folding is pinned: ICU4X `icu_normalizer` and `icu_casemap`
//! 2.4.0 (one Unicode data version for all three steps), exact versions in the workspace, and
//! the vectors in `tests/name_key.rs`. A different folding is a new tag (`/v2`) and a product
//! migration that recomputes every stored key (`aster_forge_db_migration::NameKeyColumns`),
//! never a silent library update.

use std::borrow::Cow;
use std::fmt;

use aster_forge_crypto::Sha256Hasher;
use icu_casemap::CaseMapperBorrowed;
use icu_normalizer::{ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed};

/// The tag in front of every key's hash input; its version names the folding rule.
const KEY_TAG: &[u8] = b"com.astercosm.forge.name_key/v1";

/// The 16-byte key of a [`FoldedName`]: what a unique index holds in place of the name.
///
/// Only [`FoldedName::key`] computes one, and reading a stored key (feature `name-key` adds the
/// `sea-orm` value traits, column type `binary(16)` / `bytea` / `blob(16)`) accepts exactly 16
/// bytes. `Debug` prints the bytes as hex.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NameKey([u8; NameKey::LEN]);

impl NameKey {
    /// The key's length in bytes.
    pub const LEN: usize = 16;

    /// The key's bytes, as stored.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    /// A stored key: exactly [`Self::LEN`] bytes, or `None`.
    fn from_stored(bytes: &[u8]) -> Option<Self> {
        <[u8; Self::LEN]>::try_from(bytes).ok().map(Self)
    }
}

impl fmt::Debug for NameKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "NameKey({})",
            aster_forge_crypto::bytes_to_hex(&self.0)
        )
    }
}

/// A name in its folded form (the module's rule) with its [`NameKey`]. Fold the name a product
/// looks up once, then go by [`Self::key`] and confirm each candidate with [`Self::matches`].
///
/// Two `FoldedName`s are equal when their folded forms are. `Debug` prints the key only: names
/// can be personal data.
#[derive(Clone, PartialEq, Eq)]
pub struct FoldedName {
    folded: String,
    key: NameKey,
}

impl FoldedName {
    /// The folded form of `name` and its key.
    #[must_use]
    pub fn new(name: &str) -> Self {
        let folded = fold(name);
        let mut hasher = Sha256Hasher::new();
        hasher.update(KEY_TAG).update_framed(folded.as_bytes());
        let digest = hasher.finalize();
        let mut key = [0; NameKey::LEN];
        for (byte, digest_byte) in key.iter_mut().zip(digest) {
            *byte = digest_byte;
        }
        Self {
            folded,
            key: NameKey(key),
        }
    }

    /// The key of this name: the value of the key column.
    #[must_use]
    pub const fn key(&self) -> NameKey {
        self.key
    }

    /// Whether `stored` is the same name: its folded form equals this one. Confirms a row found
    /// by key, so a key collision never returns the wrong row.
    #[must_use]
    pub fn matches(&self, stored: &str) -> bool {
        fold(stored) == self.folded
    }
}

impl fmt::Debug for FoldedName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FoldedName")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// NFD, full case folding, `ı` to `i`, NFC: the module's rule.
fn fold(name: &str) -> String {
    let decomposed = DecomposingNormalizerBorrowed::new_nfd().normalize(name);
    let folded = CaseMapperBorrowed::new().fold_string(&decomposed);
    let folded: Cow<'_, str> = if folded.contains('\u{131}') {
        Cow::Owned(folded.replace('\u{131}', "i"))
    } else {
        folded
    };
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(&folded)
        .into_owned()
}

/// The `sea-orm` value traits: a `NameKey` is an entity field of column type `Binary(16)`
/// (`binary(16)` on `MySQL`, `bytea` on `PostgreSQL`, `blob(16)` on `SQLite`), written as
/// bytes and read back only when exactly 16 bytes long.
mod value {
    use sea_orm::sea_query::{ArrayType, ColumnType, Nullable, ValueType, ValueTypeErr};
    use sea_orm::{
        ActiveValue, ColIdx, DbErr, IntoActiveValue, QueryResult, TryGetError, TryGetable, Value,
    };

    use super::NameKey;

    impl From<NameKey> for Value {
        fn from(key: NameKey) -> Self {
            Self::Bytes(Some(key.0.to_vec()))
        }
    }

    impl TryGetable for NameKey {
        fn try_get_by<I: ColIdx>(res: &QueryResult, index: I) -> Result<Self, TryGetError> {
            let bytes = Vec::<u8>::try_get_by(res, index)?;
            Self::from_stored(&bytes).ok_or_else(|| {
                TryGetError::DbErr(DbErr::Type(
                    "a stored name key is not 16 bytes long".to_owned(),
                ))
            })
        }
    }

    impl ValueType for NameKey {
        fn try_from(value: Value) -> Result<Self, ValueTypeErr> {
            match value {
                Value::Bytes(Some(bytes)) => Self::from_stored(&bytes).ok_or(ValueTypeErr),
                _ => Err(ValueTypeErr),
            }
        }

        fn type_name() -> String {
            "NameKey".to_owned()
        }

        fn array_type() -> ArrayType {
            ArrayType::Bytes
        }

        fn column_type() -> ColumnType {
            // NameKey::LEN, as the column's declared length.
            ColumnType::Binary(16)
        }
    }

    impl Nullable for NameKey {
        fn null() -> Value {
            Value::Bytes(None)
        }
    }

    impl IntoActiveValue<Self> for NameKey {
        fn into_active_value(self) -> ActiveValue<Self> {
            ActiveValue::Set(self)
        }
    }
}
