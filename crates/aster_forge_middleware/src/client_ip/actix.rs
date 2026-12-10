//! Actix helpers for trusted-proxy-aware client IP extraction.
//!
//! The product-neutral parsing rules live in `aster_forge_utils::net`. This module only adapts
//! Actix `HeaderMap` values into those helpers so application services do not need to repeat
//! `X-Forwarded-For` extraction code.

use std::net::IpAddr;

use actix_web::HttpRequest;
use actix_web::http::header::HeaderMap;
use aster_forge_utils::net::TrustedProxies;

/// The connection's direct peer (`HttpRequest::peer_addr`), never a header; `None` on a Unix
/// socket. Middleware on a `ServiceRequest` passes `req.request()`.
#[must_use]
pub fn direct_peer(request: &HttpRequest) -> Option<IpAddr> {
    request.peer_addr().map(|peer| peer.ip())
}

/// The request's client IP: the direct peer, or behind a trusted proxy the `X-Forwarded-For`
/// hop; `None` without a peer, whatever the headers say.
#[must_use]
pub fn client_ip(request: &HttpRequest, trusted: &TrustedProxies) -> Option<IpAddr> {
    crate::client_ip::client_ip(
        direct_peer(request),
        request
            .headers()
            .get_all("x-forwarded-for")
            .map(|value| value.to_str().ok()),
        trusted,
    )
}

/// Resolves the client IP from Actix headers, a direct peer IP, and the trusted proxy list.
///
/// `X-Forwarded-For` is trusted only when `peer` is covered by `trusted`. Parse the list once at
/// startup ([`TrustedProxies::parse`] or the configuration's deserialization), which refuses an
/// invalid entry.
#[must_use]
pub fn real_ip_from_headers(headers: &HeaderMap, peer: IpAddr, trusted: &TrustedProxies) -> IpAddr {
    crate::client_ip::real_ip(
        headers
            .get_all("x-forwarded-for")
            .map(|value| value.to_str().ok()),
        peer,
        trusted,
    )
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use actix_web::test as actix_test;
    use aster_forge_utils::net::TrustedProxies;

    use super::real_ip_from_headers;

    #[test]
    fn a_single_address_entry_trusts_only_that_peer() {
        let trusted = TrustedProxies::parse(&["192.168.1.1"]).unwrap();
        let req = actix_test::TestRequest::default()
            .insert_header(("X-Forwarded-For", "203.0.113.10"))
            .to_srv_request();

        assert_eq!(
            real_ip_from_headers(req.headers(), "192.168.1.1".parse().unwrap(), &trusted),
            "203.0.113.10".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            real_ip_from_headers(req.headers(), "192.168.1.2".parse().unwrap(), &trusted),
            "192.168.1.2".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn real_ip_stops_at_first_untrusted_hop_from_trusted_peer() {
        let trusted = TrustedProxies::parse(&["10.0.0.0/8"]).unwrap();
        for (peer, forwarded, expected) in [
            ("10.0.0.5", "203.0.113.10, 198.51.100.2", "198.51.100.2"),
            ("10.0.0.5", "203.0.113.10, 10.0.0.9", "203.0.113.10"),
            ("10.0.0.5", "203.0.113.10", "203.0.113.10"),
            ("10.0.0.5", "203.0.113.10, not-an-ip, 10.0.0.9", "10.0.0.5"),
            ("10.0.0.5", "10.0.0.8, 10.0.0.9", "10.0.0.5"),
            ("198.51.100.2", "203.0.113.10, 10.0.0.9", "198.51.100.2"),
        ] {
            let req = actix_test::TestRequest::default()
                .insert_header(("X-Forwarded-For", forwarded))
                .to_srv_request();
            assert_eq!(
                real_ip_from_headers(req.headers(), peer.parse().unwrap(), &trusted),
                expected.parse::<IpAddr>().unwrap(),
                "peer={peer}, forwarded={forwarded}"
            );
        }
    }

    #[test]
    fn real_ip_falls_back_to_peer_for_invalid_header() {
        let req = actix_test::TestRequest::default()
            .insert_header(("X-Forwarded-For", "not-an-ip"))
            .to_srv_request();

        assert_eq!(
            real_ip_from_headers(
                req.headers(),
                "10.0.0.5".parse::<IpAddr>().unwrap(),
                &TrustedProxies::parse(&["10.0.0.0/8"]).unwrap(),
            ),
            "10.0.0.5".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn real_ip_accepts_forwarded_values_with_ports() {
        let trusted = TrustedProxies::parse(&["10.0.0.0/8"]).unwrap();

        for (forwarded, expected) in [
            ("203.0.113.10:54321, 10.0.0.5", "203.0.113.10"),
            ("[2001:db8::1]:443, 10.0.0.5", "2001:db8::1"),
        ] {
            let req = actix_test::TestRequest::default()
                .insert_header(("X-Forwarded-For", forwarded))
                .to_srv_request();

            assert_eq!(
                real_ip_from_headers(
                    req.headers(),
                    "10.0.0.5".parse::<IpAddr>().unwrap(),
                    &trusted,
                ),
                expected.parse::<IpAddr>().unwrap()
            );
        }
    }
}

#[cfg(test)]
mod repeated_header_regression {
    use super::*;
    #[test]
    fn trusted_proxy_appended_field_wins_over_spoofed_first_field() {
        let mut headers = HeaderMap::new();
        headers.append(
            "x-forwarded-for"
                .parse::<actix_web::http::header::HeaderName>()
                .unwrap(),
            "6.6.6.6".parse().unwrap(),
        );
        headers.append(
            "x-forwarded-for"
                .parse::<actix_web::http::header::HeaderName>()
                .unwrap(),
            "198.51.100.2".parse().unwrap(),
        );
        let trusted = TrustedProxies::parse(&["10.0.0.0/8"]).unwrap();
        assert_eq!(
            real_ip_from_headers(&headers, "10.0.0.1".parse().unwrap(), &trusted),
            "198.51.100.2".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            real_ip_from_headers(&headers, "192.0.2.1".parse().unwrap(), &trusted),
            "192.0.2.1".parse::<IpAddr>().unwrap()
        );
        headers.append(
            "x-forwarded-for"
                .parse::<actix_web::http::header::HeaderName>()
                .unwrap(),
            "invalid".parse().unwrap(),
        );
        assert_eq!(
            real_ip_from_headers(&headers, "10.0.0.1".parse().unwrap(), &trusted),
            "10.0.0.1".parse::<IpAddr>().unwrap()
        );
    }
}
