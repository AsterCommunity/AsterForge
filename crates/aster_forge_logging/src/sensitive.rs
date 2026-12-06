//! The redacting wrapper for secrets and personal data (#294).

use std::fmt;

/// A secret or personal value that never reaches a log.
///
/// - `Debug` prints `<redacted>`, so a derived `Debug` on a struct holding one stays safe and
///   `?value` in a logging macro prints `<redacted>`.
/// - There is no `Display`, so `%value` does not compile, and no `Serialize`.
/// - There is no `Hash`, which would hand the value to the caller's `Hasher`; code that needs a
///   hash takes the value out with [`expose`](Self::expose) first.
/// - It is not a field value either, so `name = value` does not compile.
/// - [`expose`](Self::expose) and [`into_inner`](Self::into_inner) are the only ways to the value,
///   which keeps every read visible in review.
///
/// It does not wipe memory: a secret that needs wiping keeps `Zeroizing` inside,
/// `Sensitive<Zeroizing<String>>`.
///
/// ```
/// use aster_forge_logging::Sensitive;
///
/// let token = Sensitive::new("tok_123".to_owned());
/// assert_eq!(format!("{token:?}"), "<redacted>");
/// assert_eq!(token.expose(), "tok_123");
/// ```
///
/// Neither its `Display` nor the value itself goes into a field:
///
/// ```compile_fail,E0277
/// let api_key = aster_forge_logging::Sensitive::new("tok_123");
/// aster_forge_logging::info!(%api_key, "key rotated");
/// ```
///
/// ```compile_fail,E0277
/// let api_key = aster_forge_logging::Sensitive::new(7_u64);
/// aster_forge_logging::info!(api_key, "key rotated");
/// ```
///
/// Nor is it hashed without taking the value out:
///
/// ```compile_fail,E0277
/// fn hashed<T: std::hash::Hash>(_: &T) {}
/// hashed(&aster_forge_logging::Sensitive::new("tok_123"));
/// ```
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Sensitive<T>(T);

impl<T> Sensitive<T> {
    /// Wraps `value`.
    pub const fn new(value: T) -> Self {
        Self(value)
    }

    /// Borrows the value. Every call is a place where the secret leaves the wrapper.
    pub const fn expose(&self) -> &T {
        &self.0
    }

    /// Unwraps the value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> From<T> for Sensitive<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T> fmt::Debug for Sensitive<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

#[cfg(test)]
mod tests;
