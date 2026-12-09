//! Public display text and asset URL validation helpers.
//!
//! Aster services often expose runtime branding or UI-shell configuration such as
//! titles, descriptions, favicons, wordmarks, and provider icons. Product crates
//! still own the concrete keys, defaults, and visibility rules. This module only
//! centralizes the repeated mechanics for trimming bounded display text,
//! rejecting control characters, and validating asset URL strings that are safe
//! to place into generated frontend HTML.

use std::fmt;
use std::marker::PhantomData;
use std::str::FromStr;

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
/// control characters. Empty is a value of its own, which a product may read as "use the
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
/// # Ok::<(), aster_forge_validation::ValidationError>(())
/// ```
pub struct DisplayText<B: TextBounds>(String, PhantomData<fn() -> B>);

impl<B: TextBounds> FromStr for DisplayText<B> {
    type Err = ValidationError;

    /// # Errors
    ///
    /// Returns a [`ValidationError`] of kind `too_long` or `control_char`, for the field
    /// `B::NAME`, without the value.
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
        Ok(Self(text.to_owned(), PhantomData))
    }
}

/// A public frontend asset URL (a favicon, a wordmark): trimmed, at most `B::MAX_BYTES` bytes,
/// without whitespace, and either a root-relative path or an absolute `http(s)` URL
/// ([`is_public_asset_url`]). Empty is a value of its own, which a product may read as "use the
/// default".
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
/// # Ok::<(), aster_forge_validation::ValidationError>(())
/// ```
pub struct PublicAssetUrl<B: TextBounds>(String, PhantomData<fn() -> B>);

impl<B: TextBounds> FromStr for PublicAssetUrl<B> {
    type Err = ValidationError;

    /// # Errors
    ///
    /// Returns a [`ValidationError`] of kind `too_long`, `whitespace` or `malformed`, for the
    /// field `B::NAME`, without the value.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let url = value.trim();
        if url.is_empty() {
            return Ok(Self(String::new(), PhantomData));
        }
        check_length::<B>(url)?;
        if url.chars().any(char::is_whitespace) {
            return Err(ValidationError::new(
                ValidationErrorKind::Whitespace,
                B::NAME,
                format!("{} cannot contain whitespace", B::NAME),
            ));
        }
        if !is_public_asset_url(url) {
            return Err(ValidationError::new(
                ValidationErrorKind::Malformed,
                B::NAME,
                format!(
                    "{} must be an absolute http(s) URL or a root-relative path",
                    B::NAME
                ),
            ));
        }
        Ok(Self(url.to_owned(), PhantomData))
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
                Self(String::new(), PhantomData)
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

/// Whether a value is a root-relative path or an absolute `http(s)` URL, the shape
/// [`PublicAssetUrl`] accepts.
#[must_use]
pub fn is_public_asset_url(value: &str) -> bool {
    value.starts_with('/') || value.starts_with("https://") || value.starts_with("http://")
}

#[cfg(test)]
mod tests {
    use super::{DisplayText, PublicAssetUrl, TextBounds, is_public_asset_url};

    enum Title {}
    impl TextBounds for Title {
        const MAX_BYTES: usize = 20;
        const NAME: &'static str = "title";
    }

    enum Favicon {}
    impl TextBounds for Favicon {
        const MAX_BYTES: usize = 2048;
        const NAME: &'static str = "favicon";
    }

    fn stored<T: std::str::FromStr<Err = crate::ValidationError> + std::fmt::Display>(
        value: &str,
    ) -> String {
        value.parse::<T>().unwrap().to_string()
    }

    #[test]
    fn display_text_trims_allows_empty_and_rejects_control_characters() {
        assert_eq!(stored::<DisplayText<Title>>("  Aster  "), "Aster");
        assert_eq!(stored::<DisplayText<Title>>("  "), "");
        assert_eq!(
            "  ".parse::<DisplayText<Title>>().unwrap(),
            DisplayText::default()
        );
        assert_eq!(stored::<DisplayText<Title>>(&"a".repeat(20)).len(), 20);
        assert!("a".repeat(21).parse::<DisplayText<Title>>().is_err());
        assert!("hello\nworld".parse::<DisplayText<Title>>().is_err());
        assert_eq!(DisplayText::<Title>::default().as_str(), "");
        // The stored form parses back unchanged.
        assert_eq!(stored::<DisplayText<Title>>("Aster"), "Aster");
    }

    #[test]
    fn public_asset_url_trims_allows_empty_and_rejects_invalid_values() {
        assert_eq!(
            stored::<PublicAssetUrl<Favicon>>("  /assets/icon.svg?v=1  "),
            "/assets/icon.svg?v=1"
        );
        assert_eq!(stored::<PublicAssetUrl<Favicon>>("  "), "");
        for refused in [
            "https://cdn.example.com/icon 1.svg",
            "javascript:alert(1)",
            "icons/favicon.svg",
        ] {
            assert!(
                refused.parse::<PublicAssetUrl<Favicon>>().is_err(),
                "{refused}"
            );
        }
        assert!(is_public_asset_url("/favicon.svg"));
        assert!(is_public_asset_url("https://cdn.example.com/favicon.svg"));
        assert!(is_public_asset_url("http://cdn.example.com/favicon.svg"));
        assert!(!is_public_asset_url("favicon.svg"));
    }
}
