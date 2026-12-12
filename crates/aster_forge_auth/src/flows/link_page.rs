//! The URL of a mailed link: the product's page on its public origin, the secret in the fragment.

use aster_forge_utils::url::PublicOrigin;

use crate::verification::LinkSecret;

/// The header a link's landing page sends, so the page's URL (its fragment holds no secret for
/// the server, but the page may move it to a query) never leaves in a `Referer`.
pub const LINK_PAGE_REFERRER_POLICY: (&str, &str) = ("Referrer-Policy", "no-referrer");

/// The product's page a mailed link opens: a path on the public origin fixed at the request (one
/// of the policy's origins, [`FlowPolicy`](super::FlowPolicy)). The product chooses only the
/// path; Forge builds the URL (`LinkMail::url`), with the secret in the fragment, which a browser
/// never sends to a server and a mail scanner's prefetch cannot consume. The page reads the
/// fragment with script and submits it with `POST` (a `GET` must never consume a link: prefetches
/// follow `GET`s, RFC 9110 §9.2.1), and sends [`LINK_PAGE_REFERRER_POLICY`]. On a plain `http://`
/// origin (the operator's choice, a LAN install say) that `POST` carries the token in cleartext:
/// the deployment owns that risk.
///
/// Declare each page as a `const`, so a bad path is a compile error (built at run time, it
/// panics):
///
/// ```
/// use aster_forge_auth::flows::LinkPage;
/// const RESET: LinkPage = LinkPage::new("/auth/reset-password");
/// ```
///
/// A path that is not one fails to compile:
///
/// ```compile_fail,E0080
/// use aster_forge_auth::flows::LinkPage;
/// const RESET: LinkPage = LinkPage::new("/reset?token=");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkPage(&'static str);

impl LinkPage {
    /// The page at `path`: it starts with one `/`, and holds only RFC 3986 path characters
    /// (letters, digits, `/`, `-._~`, `!$&'()*+,;=`, `:` and `@`): no `?` or `#` (the fragment
    /// is Forge's), no `%` (no escapes), no space, `\`, `"`, `<` or `>`.
    ///
    /// # Panics
    ///
    /// When `path` breaks a rule above; in a `const` item that is a compile error.
    #[must_use]
    pub const fn new(path: &'static str) -> Self {
        let mut rest = path.as_bytes();
        assert!(
            matches!(rest, [b'/', ..]) && !matches!(rest, [b'/', b'/', ..]),
            "a link page is a path starting with one `/`"
        );
        while let [byte, tail @ ..] = rest {
            assert!(
                byte.is_ascii_alphanumeric()
                    || matches!(
                        *byte,
                        b'/' | b'-'
                            | b'.'
                            | b'_'
                            | b'~'
                            | b'!'
                            | b'$'
                            | b'&'
                            | b'\''
                            | b'('
                            | b')'
                            | b'*'
                            | b'+'
                            | b','
                            | b';'
                            | b'='
                            | b':'
                            | b'@'
                    ),
                "a link page holds only RFC 3986 path characters, without `%`"
            );
            rest = tail;
        }
        Self(path)
    }
}

/// `origin` + `page` + `#token=<secret>` (and `&pending=<id>` for the external mail step). The
/// secret is base64url and the id hex, both safe in a fragment as they are.
pub(super) fn link_url(
    origin: &PublicOrigin,
    page: LinkPage,
    secret: &LinkSecret,
    pending: Option<&str>,
) -> String {
    let mut url = format!("{}{}#token={}", origin.as_str(), page.0, secret.expose());
    if let Some(pending) = pending {
        url.push_str("&pending=");
        url.push_str(pending);
    }
    url
}

#[cfg(test)]
mod tests;
