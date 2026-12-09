//! Case- and form-insensitive name keys (feature `name-key`): one rule for names that must be
//! unique regardless of case and Unicode form, the same on `SQLite`, `PostgreSQL` and `MySQL`,
//! with no database collation involved.
//!
//! A product stores the name as the user wrote it and, next to it, the 16-byte
//! [`NameKey`](crate::name_key::NameKey) of its [`FoldedName`](crate::name_key::FoldedName), in a 16-byte binary column (`aster_forge_db_migration::ddl::name_key`)
//! that takes the name's place in the unique index. A lookup goes by key and confirms with
//! [`FoldedName::matches`](crate::name_key::FoldedName::matches):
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
//! key. The rule is stricter than clients: `straße` and `strasse` are one name, which Windows
//! does not think, so a product may refuse a pair a client allows. It is never looser than
//! Windows (NTFS upper-cases each character) or macOS (canonical decomposition and case
//! folding), with one documented exception: U+0345 COMBINING GREEK YPOGEGRAMMENI next to another
//! combining mark. Upper-casing it gives a spacing capital iota, which changes the order of the
//! marks, so no rule can follow both Windows and canonical equivalence there: Windows treats
//! `α` U+0345 U+0301 and `ΑΙ` U+0301 as one name, while their folded forms are `άι` and `αί`.
//! Compatibility characters stay apart (`Ａ` is not `A`), as on both systems.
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
//! scope the chance of any collision is about 10^-27. Crafting a colliding pair takes about 2^64
//! work, and both names of the pair are the crafter's own choice; blocking a given name someone
//! else uses takes a second preimage, about 2^128 work. That holds for a single global scope
//! (player names) too.
//!
//! The key is not secret: it is an unsalted hash, so a dictionary of likely names (player names,
//! common file names) reverses it. Treat a key like the name it stands for; `Debug` prints
//! neither.
//!
//! # Stability
//!
//! The keys are stored, so the folding is pinned: ICU4X `icu_normalizer` and `icu_casemap`
//! 2.4.0 and their data crates (`icu_normalizer_data`, `icu_casemap_data`,
//! `icu_properties_data`), all exactly `=2.4.0`, which carry Unicode 18.0.0 for all three steps;
//! and the vectors in `tests/name_key.rs`. `icu_normalizer` and its data are the crate's one
//! normalizer, in every build (file names and email addresses compose with it too, #513); the
//! others come with feature `name-key`. Unicode's stability
//! policies freeze the folding of assigned characters, so the vectors cannot see a data update;
//! the exact pins can. The price for a product: no `icu_normalizer`, `icu_casemap` or their data
//! above 2.4.x anywhere in its dependency graph (today `idna` asks for `^2.2`). A different
//! folding or Unicode version is a new tag (`/v2`) and a product migration that recomputes every
//! stored key (`aster_forge_db_migration::NameKeyColumns`), never a silent library update.
//!
//! # In a product's entity
//!
//! `NameKey` implements the `sea-orm` value traits (column type `Binary(16)`: `binary(16)` on
//! `MySQL`, `bytea` on `PostgreSQL`, `blob(16)` on `SQLite`) and `serde` (32 lowercase hex
//! characters; anything else is refused), so an entity that derives `Serialize` and
//! `Deserialize` takes the field as it is and reads back what it writes. In `OpenAPI` it is a
//! string:
//!
//! ```ignore
//! /// Case- and form-insensitive key of `name`: `FoldedName::new(&name).key()`.
//! #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
//! pub name_key: NameKey,
//! ```
//!
//! The key in a response reveals nothing the name beside it does not. A product that keeps it
//! out anyway with `#[serde(skip_serializing)]` gets a model that cannot read its own output (no
//! `Default` fills the missing field), so only for models it never deserializes.

use std::borrow::Cow;
use std::fmt;

use aster_forge_crypto::Sha256Hasher;
use icu_casemap::CaseMapperBorrowed;

use crate::unicode::{nfc, nfd};

/// The tag in front of every key's hash input; its version names the folding rule.
const KEY_TAG: &[u8] = b"com.astercosm.forge.name_key/v1";

/// The 16-byte key of a [`FoldedName`]: what a unique index holds in place of the name.
///
/// Only [`FoldedName::key`] computes one; reading a stored key (the `sea-orm` value traits) or a
/// serialized one (`serde`, 32 lowercase hex characters) accepts exactly 16 bytes. `Debug` prints
/// no bytes: a key reveals a guessable name (see the module docs).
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
        formatter.write_str("NameKey(..)")
    }
}

/// A name in its folded form (the module's rule) with its [`NameKey`]. Fold the name a product
/// looks up once, then go by [`Self::key`] and confirm each candidate with [`Self::matches`].
///
/// Two `FoldedName`s are equal when their folded forms are. `Debug` prints neither the name nor
/// its key: names can be personal data, and the key reveals a guessable one.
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
        formatter.write_str("FoldedName(..)")
    }
}

/// NFD, full case folding, `ı` to `i`, NFC: the module's rule.
fn fold(name: &str) -> String {
    let decomposed = nfd(name);
    let folded = CaseMapperBorrowed::new().fold_string(&decomposed);
    let folded: Cow<'_, str> = if folded.contains('\u{131}') {
        Cow::Owned(folded.replace('\u{131}', "i"))
    } else {
        folded
    };
    nfc(&folded).into_owned()
}

mod serde_impl;
mod value;
