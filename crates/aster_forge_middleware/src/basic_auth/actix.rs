//! Actix: parse `Authorization: Basic` and build the `WWW-Authenticate` challenge.
//!
//! ```
//! use actix_web::{HttpRequest, HttpResponse, http::header};
//! use aster_forge_middleware::basic_auth::actix::{BasicCredentials, BasicRealm, basic_challenge};
//!
//! const REALM: BasicRealm = BasicRealm::new("Example WebDAV");
//!
//! fn credentials(request: &HttpRequest) -> Result<BasicCredentials, HttpResponse> {
//!     BasicCredentials::parse(request.headers()).ok_or_else(|| {
//!         HttpResponse::Unauthorized()
//!             .insert_header((header::WWW_AUTHENTICATE, basic_challenge(REALM)))
//!             .finish()
//!     })
//! }
//! ```

use actix_web::http::header::{self, HeaderMap, HeaderValue};
use base64::{Engine, prelude::BASE64_STANDARD};

/// Largest accepted `Authorization` header value, in bytes.
pub const MAX_AUTHORIZATION_HEADER_LEN: usize = 8192;
/// Largest accepted decoded username, in bytes.
pub const MAX_USERNAME_LEN: usize = 256;
/// Largest accepted decoded password, in bytes.
pub const MAX_PASSWORD_LEN: usize = 4096;

/// The `user:password` pair of one `Authorization: Basic` header, split at the first `:` (a
/// password may contain `:`). `Debug` shows neither field.
pub struct BasicCredentials {
    username: String,
    password: String,
}

impl BasicCredentials {
    /// The credentials of a request with exactly one `Authorization` header: a case-insensitive
    /// `Basic` scheme (RFC 9110 §11.1), one or more spaces, then standard Base64 of a UTF-8
    /// `user:password`.
    ///
    /// `None` for a missing or repeated header, a value over [`MAX_AUTHORIZATION_HEADER_LEN`],
    /// another scheme, invalid Base64 or UTF-8, a missing `:`, a username over
    /// [`MAX_USERNAME_LEN`] or a password over [`MAX_PASSWORD_LEN`] bytes, or a control character
    /// in either. Answer it with the same `401` and [`basic_challenge`] as wrong credentials.
    #[must_use]
    pub fn parse(headers: &HeaderMap) -> Option<Self> {
        let (scheme, encoded) = single_bounded_authorization(headers)?
            .to_str()
            .ok()?
            .split_once(' ')?;
        // RFC 9110 allows `1*SP` between the scheme and the token.
        let encoded = encoded.trim_start_matches(' ');
        if !scheme.eq_ignore_ascii_case("Basic") || encoded.is_empty() {
            return None;
        }
        let mut decoded = String::from_utf8(BASE64_STANDARD.decode(encoded).ok()?).ok()?;
        let (username, password) = decoded.split_once(':')?;
        if username.len() > MAX_USERNAME_LEN
            || password.len() > MAX_PASSWORD_LEN
            || username.chars().any(char::is_control)
            || password.chars().any(char::is_control)
        {
            return None;
        }
        let username_len = username.len();
        let password = password.to_owned();
        // The username is the prefix before the `:`, so the cut is a character boundary.
        decoded.truncate(username_len);
        Some(Self {
            username: decoded,
            password,
        })
    }

    /// The username, as sent.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The password, as sent.
    #[must_use]
    pub fn password(&self) -> &str {
        &self.password
    }
}

impl std::fmt::Debug for BasicCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BasicCredentials(..)")
    }
}

/// Returns the only `Authorization` value when it is within [`MAX_AUTHORIZATION_HEADER_LEN`].
fn single_bounded_authorization(headers: &HeaderMap) -> Option<&HeaderValue> {
    let mut values = headers.get_all(header::AUTHORIZATION);
    let value = values.next()?;
    if values.next().is_some() || value.len() > MAX_AUTHORIZATION_HEADER_LEN {
        return None;
    }
    Some(value)
}

/// The `WWW-Authenticate` value of a Basic challenge for `realm`:
/// `Basic realm="<realm>", charset="UTF-8"` (RFC 7617 §2.1, so clients encode non-ASCII
/// credentials as UTF-8, which [`BasicCredentials::parse`] expects).
///
/// # Panics
///
/// Never: a [`BasicRealm`] is printable ASCII without quotes, which a header value accepts.
#[must_use]
#[expect(
    clippy::expect_used,
    reason = "a BasicRealm is printable ASCII without quotes or backslashes, which a header value \
              accepts"
)]
pub fn basic_challenge(realm: BasicRealm) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "Basic realm=\"{}\", charset=\"UTF-8\"",
        realm.as_str()
    ))
    .expect("a BasicRealm is a valid header value")
}

mod realm;

pub use realm::BasicRealm;

#[cfg(test)]
mod tests;
