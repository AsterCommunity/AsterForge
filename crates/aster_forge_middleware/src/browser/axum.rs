//! [`BrowserHeaders`] from an Axum request's parts.

use aster_forge_auth::browser::CSRF_HEADER;
use aster_forge_utils::url::RequestOrigin;
use http::request::Parts;
use http::{HeaderMap, header};

use super::{BrowserHeaders, MissingRequestOrigin, SEC_FETCH_SITE, utf8_or_invalid};

impl<'a> BrowserHeaders<'a> {
    /// The headers of the request `parts` came from (a `FromRequestParts` extractor's parts, or
    /// `Request::into_parts`), with the [`RequestOrigin`] `client_address` stored on it.
    ///
    /// # Errors
    ///
    /// [`MissingRequestOrigin`] when `client_ip::axum::client_address` is not installed.
    pub fn from_axum(parts: &'a Parts) -> Result<Self, MissingRequestOrigin> {
        let request_origin = parts
            .extensions
            .get::<RequestOrigin>()
            .cloned()
            .ok_or(MissingRequestOrigin)?;
        let headers = &parts.headers;
        Ok(Self {
            method: parts.method.as_str(),
            cookies: headers
                .get_all(header::COOKIE)
                .iter()
                .map(|value| utf8_or_invalid(value.to_str()))
                .collect(),
            request_origin,
            origin: one(headers, header::ORIGIN.as_str()),
            referer: one(headers, header::REFERER.as_str()),
            sec_fetch_site: one(headers, SEC_FETCH_SITE),
            csrf_token: one(headers, CSRF_HEADER),
            authorization: one(headers, header::AUTHORIZATION.as_str()),
        })
    }
}

/// The first `name` header, if any.
fn one<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .map(|value| utf8_or_invalid(value.to_str()))
}
