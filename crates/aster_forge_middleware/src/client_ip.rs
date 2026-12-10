//! Framework-neutral client IP resolution behind trusted proxies.
//!
//! Both adapters expose the same three functions over their request type: `direct_peer` (the
//! connection's peer, never a header), `client_ip` (the peer, or behind a trusted proxy the
//! `X-Forwarded-For` hop; `None` without a peer) and `real_ip_from_headers` (the same for an
//! explicit peer). A request without a peer (a Unix socket) never reads forwarded headers; an IP
//! rate limit puts every such request in one [`MISSING_PEER_KEY`] bucket, on both frameworks.

use std::net::{IpAddr, Ipv4Addr};

use aster_forge_utils::net::TrustedProxies;

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;

/// Where a resolved client IP came from, for the TRACE event (never the address itself).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientIpSource {
    /// The direct peer is not a trusted proxy.
    Peer,
    /// A trusted proxy's `X-Forwarded-For` chain named the client.
    ForwardedFor,
    /// A trusted proxy sent no usable chain (missing, malformed or entirely trusted).
    PeerFallback,
}

impl ClientIpSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Peer => "peer",
            Self::ForwardedFor => "forwarded_for",
            Self::PeerFallback => "peer_fallback",
        }
    }
}

/// The IP rate-limit key of a request without a direct peer (a Unix socket): every such request
/// shares this one bucket. Deployments served over a socket disable IP limits or key by
/// something else.
///
/// It is `127.0.0.1`, so peerless requests also share the bucket of real loopback clients (a
/// local health probe, a sidecar on the same host): they are limited together.
pub const MISSING_PEER_KEY: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// The client IP of a request with direct peer `peer`: `None` without a peer, whatever the
/// headers say.
pub(crate) fn client_ip<'a>(
    peer: Option<IpAddr>,
    forwarded_for: impl IntoIterator<Item = Option<&'a str>>,
    trusted: &TrustedProxies,
) -> Option<IpAddr> {
    peer.map(|peer| real_ip(forwarded_for, peer, trusted))
}

/// Resolves the client IP from the `X-Forwarded-For` values of one request (`None` for a value
/// that is not visible ASCII), the direct peer and the trusted proxy list.
///
/// `X-Forwarded-For` is read only when `peer` is a trusted proxy. A non-text or blank value makes
/// the whole chain untrustworthy, so the peer is used, as it is when no untrusted hop remains.
pub(crate) fn real_ip<'a>(
    forwarded_for: impl IntoIterator<Item = Option<&'a str>>,
    peer: IpAddr,
    trusted: &TrustedProxies,
) -> IpAddr {
    let (ip, source) = resolve(forwarded_for, peer, trusted);
    aster_forge_logging::trace!(source = source.as_str(), "client IP resolved");
    ip
}

fn resolve<'a>(
    forwarded_for: impl IntoIterator<Item = Option<&'a str>>,
    peer: IpAddr,
    trusted: &TrustedProxies,
) -> (IpAddr, ClientIpSource) {
    if !trusted.contains(peer) {
        return (peer, ClientIpSource::Peer);
    }
    let mut chain = String::new();
    for value in forwarded_for {
        // Do not join malformed or empty fields into a seemingly valid proxy chain.
        let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
            return (peer, ClientIpSource::PeerFallback);
        };
        if !chain.is_empty() {
            chain.push(',');
        }
        chain.push_str(value);
    }
    let ip = aster_forge_utils::net::real_ip_from_forwarded_for(Some(&chain), peer, trusted);
    // A hop equal to the trusted peer is itself trusted and skipped, so only a fallback returns
    // the peer.
    let source = if ip == peer {
        ClientIpSource::PeerFallback
    } else {
        ClientIpSource::ForwardedFor
    };
    (ip, source)
}

#[cfg(test)]
mod tests;
