//! The cookies Forge's own tests send back: the prefix `aster-forge`, over HTTPS.

use aster_forge_auth::cookies::{CookiePrefix, CookieTransport};
use aster_forge_auth::sessions::PendingToken;
use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};
use aster_forge_utils::url::PublicSiteOrigins;

/// Forge's own tests name their cookies with the prefix `aster-forge`, over HTTPS.
pub fn https() -> CookieTransport {
    let origin = TrustedProxies::default().request_origin(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 7)),
        OriginFields {
            scheme: Scheme::Https,
            host: Some("forge.example.com"),
            forwarded_proto: None,
            forwarded_host: None,
        },
    );
    CookieTransport::for_request(
        &origin,
        &PublicSiteOrigins::default(),
        CookiePrefix::new("aster-forge").expect("a token"),
    )
}

/// The `Cookie` header a browser sends back for the pending sign-in `pending`: its cookie, named
/// and valued as Forge set it.
pub fn pending_header(pending: &PendingToken) -> String {
    let set = https().render(&pending.cookie());
    set.as_str()
        .split(';')
        .next()
        .unwrap_or_default()
        .to_owned()
}
