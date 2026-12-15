//! [`BrowserHeaders`] from an Actix request.

use actix_web::http::header::{self, HeaderMap};
use actix_web::{HttpMessage as _, HttpRequest};
use aster_forge_auth::browser::CSRF_HEADER;
use aster_forge_utils::url::RequestOrigin;

use super::{BrowserHeaders, MissingRequestOrigin, SEC_FETCH_SITE, utf8_or_invalid};

impl<'a> BrowserHeaders<'a> {
    /// The headers of `req`, with the [`RequestOrigin`] `ClientAddressMiddleware` stored on it.
    ///
    /// # Errors
    ///
    /// [`MissingRequestOrigin`] when `ClientAddressMiddleware` is not installed.
    pub fn from_actix(req: &'a HttpRequest) -> Result<Self, MissingRequestOrigin> {
        let request_origin = req
            .extensions()
            .get::<RequestOrigin>()
            .cloned()
            .ok_or(MissingRequestOrigin)?;
        let headers = req.headers();
        Ok(Self {
            method: req.method().as_str(),
            cookies: headers
                .get_all(header::COOKIE)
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
