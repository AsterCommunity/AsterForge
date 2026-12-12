//! The realm a Basic challenge names, validated at compile time.

/// The realm of a `WWW-Authenticate: Basic realm="<realm>", charset="UTF-8"` challenge
/// ([`basic_challenge`](super::basic_challenge)).
///
/// A realm is non-empty printable ASCII (`' '..='~'`) without `"` or `\`, so it sits in an HTTP
/// quoted-string unescaped. It is always a product literal: name it in a `const` item, where an
/// invalid realm fails to compile.
///
/// ```
/// use aster_forge_middleware::basic_auth::actix::BasicRealm;
///
/// const REALM: BasicRealm = BasicRealm::new("AsterDrive WebDAV");
/// assert_eq!(REALM.as_str(), "AsterDrive WebDAV");
/// ```
///
/// ```compile_fail,E0080
/// use aster_forge_middleware::basic_auth::actix::BasicRealm;
///
/// const REALM: BasicRealm = BasicRealm::new("Aster \"WebDAV\"");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BasicRealm(&'static str);

impl BasicRealm {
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
        match validate(realm.as_bytes()) {
            Ok(()) => Self(realm),
            Err(problem) => panic!("{}", problem.rule()),
        }
    }

    /// The realm.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// The rule a realm breaks.
#[derive(Clone, Copy)]
enum RealmProblem {
    Empty,
    NotPrintableAscii,
}

impl RealmProblem {
    const fn rule(self) -> &'static str {
        match self {
            Self::Empty => "a Basic realm must not be empty",
            Self::NotPrintableAscii => {
                "a Basic realm must be printable ASCII without double quotes or backslashes"
            }
        }
    }
}

/// The rule `realm` breaks, if any.
const fn validate(realm: &[u8]) -> Result<(), RealmProblem> {
    if realm.is_empty() {
        return Err(RealmProblem::Empty);
    }
    let mut rest = realm;
    while let [byte, tail @ ..] = rest {
        if !matches!(*byte, b' '..=b'~') || *byte == b'"' || *byte == b'\\' {
            return Err(RealmProblem::NotPrintableAscii);
        }
        rest = tail;
    }
    Ok(())
}
