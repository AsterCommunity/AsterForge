//! The realm a metrics Basic challenge names, validated at compile time.

/// The realm of the `WWW-Authenticate: Basic realm="<realm>"` challenge a
/// [`MetricsBasicAuth`](super::MetricsBasicAuth) answers with.
///
/// A realm is non-empty printable ASCII (`' '..='~'`) without `"` or `\`, so it sits in an HTTP
/// quoted-string unescaped. It is always a product literal: name it in a `const` item, where an
/// invalid realm fails to compile.
///
/// ```
/// use aster_forge_middleware::actix::metrics_auth::MetricsRealm;
///
/// const REALM: MetricsRealm = MetricsRealm::new("AsterYggdrasil metrics");
/// assert_eq!(REALM.as_str(), "AsterYggdrasil metrics");
/// ```
///
/// ```compile_fail,E0080
/// use aster_forge_middleware::actix::metrics_auth::MetricsRealm;
///
/// const REALM: MetricsRealm = MetricsRealm::new("Aster \"metrics\"");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetricsRealm(&'static str);

impl MetricsRealm {
    /// Validates a literal realm. Meant for `const` items, where an invalid value fails
    /// compilation.
    ///
    /// # Panics
    ///
    /// Panics when `realm` is empty or holds a byte outside printable ASCII, a `"` or a `\`; in a
    /// `const` item that is a compile error.
    #[must_use]
    #[expect(
        clippy::panic,
        reason = "an invalid literal must fail const evaluation; realms are always literals"
    )]
    pub const fn new(realm: &'static str) -> Self {
        let bytes = realm.as_bytes();
        if bytes.is_empty() {
            panic!("a metrics realm must not be empty");
        }
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            if !matches!(byte, b' '..=b'~') || byte == b'"' || byte == b'\\' {
                panic!(
                    "a metrics realm must be printable ASCII without double quotes or backslashes"
                );
            }
            index += 1;
        }
        Self(realm)
    }

    /// The realm.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}
