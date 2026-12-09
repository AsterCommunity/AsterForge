//! What a credential names its account by: a [`LoginIdentifier`] (a username or an email
//! address, parsed and canonicalized by `aster_forge_validation`) or an [`ExactIdentifier`] (an
//! account name in a product namespace, matched exactly as stored).
//!
//! Both implement the sealed [`CredentialIdentifier`], which is what [`LoginBackoffKey`] buckets
//! and what `CredentialVerifier` (feature `credentials`) hands to the product's lookup. The
//! trait is sealed because the bucket encoding must stay injective across every kind: no product
//! type can choose key material that collides with another kind's bucket.
//!
//! [`LoginBackoffKey`]: crate::credentials::LoginBackoffKey

use std::borrow::Cow;

use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_validation::identity::login::LoginIdentifier;
use aster_forge_validation::{ValidationError, ValidationErrorKind};

/// Longest [`ExactIdentifier`] value, in bytes.
pub const MAX_EXACT_IDENTIFIER_BYTES: usize = 255;

/// The label of the field an [`ExactIdentifier`] validation error names.
const FIELD: &str = "identifier";

/// A parsed identifier a credential is checked under.
///
/// [`login_key`](Self::login_key) is the one value the product looks the account up by and the
/// value `CredentialAccount::login_key` (feature `credentials`) must equal byte
/// for byte. Sealed: Forge implements it for [`LoginIdentifier`] and [`ExactIdentifier`] only.
pub trait CredentialIdentifier: sealed::Sealed + Send + Sync {
    /// The key the account is looked up by and compared with, byte for byte: a
    /// [`LoginIdentifier`]'s canonical form, an [`ExactIdentifier`]'s value as submitted.
    fn login_key(&self) -> &str;
}

pub(crate) mod sealed {
    use std::borrow::Cow;

    /// The backoff bucket material of a [`CredentialIdentifier`](super::CredentialIdentifier).
    pub trait Sealed {
        /// The identifier's part of the bucket digest's input, which `LoginBackoffKey` follows
        /// with a newline and the source label. It contains no control character other than the
        /// separating newlines, and its number of newlines tells the kinds apart (see
        /// `LoginBackoffKey`).
        fn bucket_material(&self) -> Cow<'_, str>;
    }
}

impl CredentialIdentifier for LoginIdentifier {
    fn login_key(&self) -> &str {
        self.canonical()
    }
}

impl sealed::Sealed for LoginIdentifier {
    /// The canonical key alone (no newline: usernames and addresses reject control characters).
    fn bucket_material(&self) -> Cow<'_, str> {
        Cow::Borrowed(self.canonical())
    }
}

/// An account name in a product namespace, matched exactly: for accounts that are not a username
/// or an email address, such as `WebDAV` accounts.
///
/// The value is kept exactly as submitted: never trimmed, case-folded or Unicode-normalized, so
/// `My.Dav`, `my.dav` and ` My.Dav` are three identifiers, and `dav@host` is not an email address.
/// [`new`](Self::new) only rejects what no namespace can hold safely: an empty value, one over
/// [`MAX_EXACT_IDENTIFIER_BYTES`] bytes, and one containing a control character or an invisible
/// format character (Unicode category Cf, such as zero-width spaces and bidi controls, which the
/// username and email parsers refuse too). A product with stricter rules (Drive's `WebDAV`
/// accounts are 1–64 bytes of visible ASCII without `:`, as RFC 7617 requires of a Basic user-id)
/// checks them before constructing it, in its `IdentifierParser` (feature `credentials`) when it
/// verifies passwords.
///
/// The namespace keeps backoff buckets apart: the same value in two namespaces, or equal to a
/// username, never shares a bucket. The value is read through
/// [`CredentialIdentifier::login_key`], the one key the product looks the account up by. `Debug`
/// shows the namespace and never the value.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ExactIdentifier {
    namespace: ReverseDns,
    value: String,
}

impl ExactIdentifier {
    /// The identifier `value` in `namespace` (a reverse-DNS name such as
    /// `com.astercosm.drive.webdav`), as given.
    ///
    /// # Errors
    ///
    /// A [`ValidationError`] for the `identifier` field: `Empty`, `TooLong` (over
    /// [`MAX_EXACT_IDENTIFIER_BYTES`] bytes), `ControlChar` (any [`char::is_control`]) or
    /// `ForbiddenChar` (a Unicode format character, category Cf). The error never contains the
    /// input.
    pub fn new(namespace: ReverseDns, value: &str) -> Result<Self, ValidationError> {
        if value.is_empty() {
            return Err(ValidationError::new(
                ValidationErrorKind::Empty,
                FIELD,
                "identifier is required",
            ));
        }
        if value.len() > MAX_EXACT_IDENTIFIER_BYTES {
            return Err(ValidationError::new(
                ValidationErrorKind::TooLong,
                FIELD,
                format!("identifier must be at most {MAX_EXACT_IDENTIFIER_BYTES} bytes"),
            ));
        }
        if value.chars().any(char::is_control) {
            return Err(ValidationError::new(
                ValidationErrorKind::ControlChar,
                FIELD,
                "identifier must not contain control characters",
            ));
        }
        if value.chars().any(is_format_char) {
            return Err(ValidationError::new(
                ValidationErrorKind::ForbiddenChar,
                FIELD,
                "identifier must not contain invisible format characters",
            ));
        }
        Ok(Self {
            namespace,
            value: value.to_owned(),
        })
    }

    /// The namespace the identifier belongs to.
    #[must_use]
    pub const fn namespace(&self) -> &ReverseDns {
        &self.namespace
    }
}

/// Unicode format characters (general category Cf: zero-width spaces, bidi controls, the soft
/// hyphen): invisible, so two names that differ only by them look identical.
fn is_format_char(c: char) -> bool {
    use unicode_properties::{GeneralCategory, UnicodeGeneralCategory as _};
    c.general_category() == GeneralCategory::Format
}

impl std::fmt::Debug for ExactIdentifier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExactIdentifier")
            .field("namespace", &self.namespace.as_str())
            .field("value", &"<redacted>")
            .finish()
    }
}

impl CredentialIdentifier for ExactIdentifier {
    /// The value, exactly as given.
    fn login_key(&self) -> &str {
        &self.value
    }
}

impl sealed::Sealed for ExactIdentifier {
    /// `exact`, the namespace and the value, separated by newlines: three newlines once the
    /// source label follows, where a [`LoginIdentifier`]'s input has one. Neither a namespace
    /// (reverse DNS) nor a value (no control characters) contains a newline, so the split is
    /// unique and no two kinds, namespaces or values share an input.
    fn bucket_material(&self) -> Cow<'_, str> {
        Cow::Owned(format!(
            "exact\n{}\n{}",
            self.namespace.as_str(),
            self.value
        ))
    }
}

#[cfg(test)]
mod tests;
