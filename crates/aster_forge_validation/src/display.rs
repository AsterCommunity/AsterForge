//! Public display text and asset URL validation helpers.
//!
//! Aster services often expose runtime branding or UI-shell configuration such as
//! titles, descriptions, favicons, wordmarks, and provider icons. Product crates
//! still own the concrete keys, defaults, and visibility rules. This module only
//! centralizes the repeated mechanics for trimming bounded display text,
//! rejecting control characters, and validating asset URL strings that are safe
//! to place into generated frontend HTML.

use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;
use std::str::FromStr;

use crate::text::{has_control, has_format_char, has_whitespace, is_trimmed};
use crate::{ValidationError, ValidationErrorKind};

/// The limit and the name of a text setting, as a marker type: `impl TextBounds for BrandingTitle
/// { const MAX_BYTES: usize = 120; const NAME: &'static str = "branding_title"; }`.
pub trait TextBounds: 'static {
    /// The longest accepted value, in bytes, after trimming.
    const MAX_BYTES: usize;
    /// The setting's name, the `field` of a refusal.
    const NAME: &'static str;
}

/// A short display text (a title, a description): trimmed, at most `B::MAX_BYTES` bytes, without
/// control characters or invisible formatting characters (Unicode category Cf, such as zero-width
/// spaces and bidi controls). Empty is a value of its own, which a product may read as "use the
/// default".
///
/// A product declares it as an `aster_forge_config::system::ConfigKey<DisplayText<B>>`, which checks a
/// saved value and reads the stored one (#512); the stored form is the trimmed text, as the
/// earlier normalizer stored it.
///
/// ```
/// use aster_forge_validation::display::{DisplayText, TextBounds};
///
/// enum BrandingTitle {}
/// impl TextBounds for BrandingTitle {
///     const MAX_BYTES: usize = 120;
///     const NAME: &'static str = "branding_title";
/// }
///
/// let title: DisplayText<BrandingTitle> = "  Aster  ".parse()?;
/// assert_eq!(title.as_str(), "Aster");
/// assert!("a\u{7}b".parse::<DisplayText<BrandingTitle>>().is_err());
///
/// // A built-in default, checked when it is compiled:
/// const DEFAULT_TITLE: DisplayText<BrandingTitle> = DisplayText::from_static("Aster");
/// assert_eq!(DEFAULT_TITLE.as_str(), "Aster");
/// # Ok::<(), aster_forge_validation::ValidationError>(())
/// ```
pub struct DisplayText<B: TextBounds>(Cow<'static, str>, PhantomData<fn() -> B>);

impl<B: TextBounds> DisplayText<B> {
    /// `text` as it is stored: a constant, without copying it. Takes exactly the texts
    /// [`FromStr`] stores unchanged: trimmed, at most `B::MAX_BYTES` bytes, without control or
    /// formatting characters. In a `const` item (or a `const { }` block) a text that breaks the
    /// rule does not compile, so a built-in default needs no runtime check:
    ///
    /// ```compile_fail,E0080
    /// use aster_forge_validation::display::{DisplayText, TextBounds};
    /// enum Title {}
    /// impl TextBounds for Title {
    ///     const MAX_BYTES: usize = 8;
    ///     const NAME: &'static str = "title";
    /// }
    /// const TITLE: DisplayText<Title> = DisplayText::from_static("far too long");
    /// # fn main() { let _ = TITLE; }
    /// ```
    ///
    /// (a text within the bound compiles:)
    ///
    /// ```
    /// use aster_forge_validation::display::{DisplayText, TextBounds};
    /// enum Title {}
    /// impl TextBounds for Title {
    ///     const MAX_BYTES: usize = 8;
    ///     const NAME: &'static str = "title";
    /// }
    /// const TITLE: DisplayText<Title> = DisplayText::from_static("short");
    /// # fn main() { let _ = TITLE; }
    /// ```
    ///
    /// # Panics
    ///
    /// When `text` breaks the rule: evaluated in a constant, a compile error. A text known only at
    /// run time is parsed ([`FromStr`]) instead.
    ///
    /// A call inside a `const fn` is checked only when that function runs in a constant: called at
    /// run time (a `match self` arm returning the value), it panics then, so wrap each such call
    /// in `const { }`.
    #[must_use]
    pub const fn from_static(text: &'static str) -> Self {
        assert!(
            is_trimmed(text),
            "DisplayText::from_static: the text must be trimmed (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        assert!(
            text.len() <= B::MAX_BYTES,
            "DisplayText::from_static: the text exceeds its byte bound (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        assert!(
            !has_control(text),
            "DisplayText::from_static: the text contains a control character (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        assert!(
            !has_format_char(text),
            "DisplayText::from_static: the text contains a formatting character (build it in a `const` item or `const {{ }}` block to check it when compiling)"
        );
        Self(Cow::Borrowed(text), PhantomData)
    }
}

impl<B: TextBounds> FromStr for DisplayText<B> {
    type Err = ValidationError;

    /// # Errors
    ///
    /// Returns a [`ValidationError`] of kind `too_long`, `control_char` or `forbidden_char`, for
    /// the field `B::NAME`, without the value.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let text = value.trim();
        check_length::<B>(text)?;
        if text.chars().any(char::is_control) {
            return Err(ValidationError::new(
                ValidationErrorKind::ControlChar,
                B::NAME,
                format!("{} cannot contain control characters", B::NAME),
            ));
        }
        if has_format_char(text) {
            return Err(ValidationError::new(
                ValidationErrorKind::ForbiddenChar,
                B::NAME,
                format!("{} cannot contain formatting characters", B::NAME),
            ));
        }
        Ok(Self(Cow::Owned(text.to_owned()), PhantomData))
    }
}

/// A public frontend asset URL (a favicon, a wordmark): trimmed, at most `B::MAX_BYTES` bytes,
/// without whitespace, control characters or invisible formatting characters, and either a path
/// starting with `/` (root-relative, or protocol-relative `//host/...`, which loads from that host
/// like an absolute URL; `/\host` is refused because browsers read `\` as `/`) or an absolute
/// `http(s)` URL ([`is_public_asset_url`]). Empty is a value of its own, which a product may read
/// as "use the default".
///
/// A product declares it as an `aster_forge_config::system::ConfigKey<PublicAssetUrl<B>>` (#512); the
/// stored form is the trimmed URL, as the earlier normalizer stored it.
///
/// ```
/// use aster_forge_validation::display::{PublicAssetUrl, TextBounds};
///
/// enum FaviconUrl {}
/// impl TextBounds for FaviconUrl {
///     const MAX_BYTES: usize = 2048;
///     const NAME: &'static str = "branding_favicon_url";
/// }
///
/// let url: PublicAssetUrl<FaviconUrl> = " /assets/icon.svg?v=1 ".parse()?;
/// assert_eq!(url.as_str(), "/assets/icon.svg?v=1");
/// assert!("javascript:alert(1)".parse::<PublicAssetUrl<FaviconUrl>>().is_err());
///
/// // A built-in default, checked when it is compiled:
/// const DEFAULT_FAVICON: PublicAssetUrl<FaviconUrl> = PublicAssetUrl::from_static("/favicon.svg");
/// assert_eq!(DEFAULT_FAVICON.as_str(), "/favicon.svg");
/// # Ok::<(), aster_forge_validation::ValidationError>(())
/// ```
pub struct PublicAssetUrl<B: TextBounds>(Cow<'static, str>, PhantomData<fn() -> B>);

impl<B: TextBounds> PublicAssetUrl<B> {
    /// `url` as it is stored: a constant, without copying it. Takes exactly the URLs [`FromStr`]
    /// stores unchanged: empty, or at most `B::MAX_BYTES` bytes without whitespace, control
    /// characters or formatting characters and either a path starting with `/` (root-relative or
    /// protocol-relative, not `/\`) or an absolute `http(s)` URL
    /// ([`is_public_asset_url`]). In a `const`
    /// item (or a `const { }` block) a URL that breaks the rule does not compile:
    ///
    /// ```compile_fail,E0080
    /// use aster_forge_validation::display::{PublicAssetUrl, TextBounds};
    /// enum Icon {}
    /// impl TextBounds for Icon {
    ///     const MAX_BYTES: usize = 64;
    ///     const NAME: &'static str = "icon";
    /// }
    /// const ICON: PublicAssetUrl<Icon> = PublicAssetUrl::from_static("javascript:alert(1)");
    /// # fn main() { let _ = ICON; }
    /// ```
    ///
    /// (a root-relative path compiles:)
    ///
    /// ```
    /// use aster_forge_validation::display::{PublicAssetUrl, TextBounds};
    /// enum Icon {}
    /// impl TextBounds for Icon {
    ///     const MAX_BYTES: usize = 64;
    ///     const NAME: &'static str = "icon";
    /// }
    /// const ICON: PublicAssetUrl<Icon> = PublicAssetUrl::from_static("/alert.svg");
    /// # fn main() { let _ = ICON; }
    /// ```
    ///
    /// # Panics
    ///
    /// When `url` breaks the rule: evaluated in a constant, a compile error. A URL known only at
    /// run time is parsed ([`FromStr`]) instead.
    ///
    /// A call inside a `const fn` is checked only when that function runs in a constant: called at
    /// run time (a `match self` arm returning the value), it panics then, so wrap each such call
    /// in `const { }`.
    #[must_use]
    pub const fn from_static(url: &'static str) -> Self {
        if !url.is_empty() {
            assert!(
                url.len() <= B::MAX_BYTES,
                "PublicAssetUrl::from_static: the URL exceeds its byte bound (build it in a `const` item or `const {{ }}` block to check it when compiling)"
            );
            assert!(
                !has_whitespace(url),
                "PublicAssetUrl::from_static: the URL contains whitespace (build it in a `const` item or `const {{ }}` block to check it when compiling)"
            );
            assert!(
                !has_control(url),
                "PublicAssetUrl::from_static: the URL contains a control character (build it in a `const` item or `const {{ }}` block to check it when compiling)"
            );
            assert!(
                !has_format_char(url),
                "PublicAssetUrl::from_static: the URL contains a formatting character (build it in a `const` item or `const {{ }}` block to check it when compiling)"
            );
            assert!(
                is_public_asset_url(url),
                "PublicAssetUrl::from_static: the URL must be an absolute http(s) URL, a root-relative path or a protocol-relative //host/... URL (build it in a `const` item or `const {{ }}` block to check it when compiling)"
            );
        }
        Self(Cow::Borrowed(url), PhantomData)
    }
}

impl<B: TextBounds> FromStr for PublicAssetUrl<B> {
    type Err = ValidationError;

    /// # Errors
    ///
    /// Returns a [`ValidationError`] of kind `too_long`, `whitespace`, `control_char`,
    /// `forbidden_char` or `malformed`, for the field `B::NAME`, without the value.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let url = value.trim();
        if url.is_empty() {
            return Ok(Self::default());
        }
        check_length::<B>(url)?;
        if url.chars().any(char::is_whitespace) {
            return Err(ValidationError::new(
                ValidationErrorKind::Whitespace,
                B::NAME,
                format!("{} cannot contain whitespace", B::NAME),
            ));
        }
        if has_control(url) {
            return Err(ValidationError::new(
                ValidationErrorKind::ControlChar,
                B::NAME,
                format!("{} cannot contain control characters", B::NAME),
            ));
        }
        if has_format_char(url) {
            return Err(ValidationError::new(
                ValidationErrorKind::ForbiddenChar,
                B::NAME,
                format!("{} cannot contain formatting characters", B::NAME),
            ));
        }
        if !is_public_asset_url(url) {
            return Err(ValidationError::new(
                ValidationErrorKind::Malformed,
                B::NAME,
                format!(
                    "{} must be an absolute http(s) URL, a root-relative path or a protocol-relative //host/... URL",
                    B::NAME
                ),
            ));
        }
        Ok(Self(Cow::Owned(url.to_owned()), PhantomData))
    }
}

fn check_length<B: TextBounds>(value: &str) -> Result<(), ValidationError> {
    if value.len() > B::MAX_BYTES {
        return Err(ValidationError::new(
            ValidationErrorKind::TooLong,
            B::NAME,
            format!("{} exceeds {} bytes", B::NAME, B::MAX_BYTES),
        ));
    }
    Ok(())
}

/// `as_str`, `is_empty`, `Display`, `Default` (empty) and the comparisons of a bounded text type,
/// whatever its marker.
macro_rules! bounded_text {
    ($name:ident) => {
        impl<B: TextBounds> $name<B> {
            /// The value, as it is stored.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Whether the value is empty.
            #[must_use]
            pub fn is_empty(&self) -> bool {
                self.0.is_empty()
            }
        }

        impl<B: TextBounds> Default for $name<B> {
            fn default() -> Self {
                Self(Cow::Borrowed(""), PhantomData)
            }
        }

        impl<B: TextBounds> Clone for $name<B> {
            fn clone(&self) -> Self {
                Self(self.0.clone(), PhantomData)
            }
        }

        impl<B: TextBounds> PartialEq for $name<B> {
            fn eq(&self, other: &Self) -> bool {
                self.0 == other.0
            }
        }

        impl<B: TextBounds> Eq for $name<B> {}

        impl<B: TextBounds> fmt::Debug for $name<B> {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter
                    .debug_tuple(stringify!($name))
                    .field(&self.0)
                    .finish()
            }
        }

        impl<B: TextBounds> fmt::Display for $name<B> {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

bounded_text!(DisplayText);
bounded_text!(PublicAssetUrl);

/// Whether a value starts with `/` (a root-relative path, or a protocol-relative `//host/...`
/// URL, but not `/\...` because browsers read `\` as `/` and it is a protocol-relative URL in
/// disguise) or is an absolute `http(s)` URL, the shape [`PublicAssetUrl`] accepts.
#[must_use]
pub const fn is_public_asset_url(value: &str) -> bool {
    if starts_with(value, "/") {
        return !matches!(value.as_bytes(), [b'/', b'\\', ..]);
    }
    starts_with(value, "https://") || starts_with(value, "http://")
}

/// `str::starts_with`, in `const`.
const fn starts_with(text: &str, prefix: &str) -> bool {
    let mut text = text.as_bytes();
    let mut prefix = prefix.as_bytes();
    loop {
        match (prefix, text) {
            ([], _) => return true,
            ([expected, prefix_rest @ ..], [byte, text_rest @ ..]) if *expected == *byte => {
                prefix = prefix_rest;
                text = text_rest;
            }
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests;
