//! The cookies Forge's own flow tests send back: the prefix `aster-forge`, over HTTPS.

use super::*;

/// The `Cookie` header a browser sends back for the pending sign-in `pending`: its cookie, named
/// and valued as Forge set it.
pub(super) fn pending_header(pending: &aster_forge_auth::sessions::PendingToken) -> String {
    let set = https().render(&pending.cookie());
    set.as_str()
        .split(';')
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// Forge's own tests name their cookies with the prefix `aster-forge`, over HTTPS.
pub(super) fn https() -> CookieTransport {
    use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};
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
        &aster_forge_utils::url::PublicSiteOrigins::default(),
        aster_forge_auth::cookies::CookiePrefix::new("aster-forge").expect("a token"),
    )
}
