//! The crate's one Unicode normalizer (#513): ICU4X `icu_normalizer` with its data crate, both
//! pinned exactly (see `name_key`'s "Stability"). File names, email addresses and the name key's
//! folding all normalize here, so they cannot disagree on the Unicode version.

use std::borrow::Cow;

use icu_normalizer::ComposingNormalizerBorrowed;
#[cfg(feature = "name-key")]
use icu_normalizer::DecomposingNormalizerBorrowed;

/// `text` in Normalization Form C; borrowed when it already is.
pub(crate) fn nfc(text: &str) -> Cow<'_, str> {
    ComposingNormalizerBorrowed::new_nfc().normalize(text)
}

/// `text` in Normalization Form D; borrowed when it already is.
#[cfg(feature = "name-key")]
pub(crate) fn nfd(text: &str) -> Cow<'_, str> {
    DecomposingNormalizerBorrowed::new_nfd().normalize(text)
}

/// Whether `text` is in Normalization Form KC: it holds no compatibility character (a fullwidth
/// letter, a ligature, a superscript) and is composed.
pub(crate) fn is_nfkc(text: &str) -> bool {
    ComposingNormalizerBorrowed::new_nfkc().is_normalized(text)
}
