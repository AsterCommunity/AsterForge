//! What a user signs in with: a username or an email address.

use crate::email::NormalizedEmail;
use crate::identity::username::{Username, UsernamePolicy};
use crate::{Result, check_input_len};

/// A parsed login identifier. Its [`canonical`](Self::canonical) key is the
/// one form account lookup, login backoff and credential checks use, so
/// spelling variants (`Alice`, ` alice `, `ALICE@Example.com`) share one key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LoginIdentifier {
    /// A username, under the product's policy.
    Username(Username),
    /// An email address.
    Email(NormalizedEmail),
}

impl LoginIdentifier {
    /// Parses `input` as an email address when it contains `@`, otherwise as
    /// a username under `usernames`.
    ///
    /// # Errors
    ///
    /// A `TooLong` error for the `identifier` field for input over
    /// [`MAX_INPUT_BYTES`](crate::MAX_INPUT_BYTES), without reading it; otherwise the username or
    /// email validation error.
    pub fn parse(input: &str, usernames: &UsernamePolicy) -> Result<Self> {
        check_input_len("identifier", input)?;
        if input.contains('@') {
            NormalizedEmail::parse(input).map(Self::Email)
        } else {
            usernames.parse(input).map(Self::Username)
        }
    }

    /// The canonical key: the username, or the normalized
    /// address. The two never collide (only addresses contain `@`).
    #[must_use]
    pub fn canonical(&self) -> &str {
        match self {
            Self::Username(username) => username.as_str(),
            Self::Email(email) => email.as_str(),
        }
    }
}

impl From<Username> for LoginIdentifier {
    fn from(username: Username) -> Self {
        Self::Username(username)
    }
}

impl From<NormalizedEmail> for LoginIdentifier {
    fn from(email: NormalizedEmail) -> Self {
        Self::Email(email)
    }
}
