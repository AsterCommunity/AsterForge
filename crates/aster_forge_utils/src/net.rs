//! Network address helpers.
//!
//! The module centralizes small network parsing rules shared by Aster services: loopback host
//! detection, the validated trusted proxy list ([`TrustedProxies`]), and the one resolved client
//! address of a request ([`ClientAddress`]).
//! The framework adapters live in `aster_forge_middleware::client_ip`; this module accepts plain strings and
//! standard address types so it remains independent of Actix, Axum, or Hyper.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use ipnet::IpNet;

/// Returns whether `host` is localhost or a loopback IP address.
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let host = trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(trimmed);

    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A validated list of trusted proxies: CIDR networks and single IP addresses.
///
/// Constructed only by validation, [`TrustedProxies::parse`] or deserialization (feature `serde`),
/// so an entry that is not an address refuses the configuration instead of silently shrinking the
/// trusted set: a typo that dropped a proxy would make every client behind it resolve to the
/// proxy's own address, sharing one rate-limit bucket and one audit IP. The default trusts no
/// proxy. Clones share the parsed list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedProxies(Arc<[IpNet]>);

impl TrustedProxies {
    /// Parses entries that are each a CIDR network (`10.0.0.0/8`, `2001:db8::/32`) or a single IP
    /// address (`192.0.2.1`, `::1`). Entries are not trimmed.
    ///
    /// # Errors
    ///
    /// [`TrustedProxyError`] for the first entry that is empty or not an address, naming its
    /// position and text.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Self, TrustedProxyError> {
        entries
            .iter()
            .zip(1_usize..)
            .map(|(entry, position)| parse_entry(position, entry.as_ref()))
            .collect::<Result<Arc<[IpNet]>, _>>()
            .map(Self)
    }

    /// Returns whether `ip` lies in one of the trusted networks.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        self.0.iter().any(|net| net.contains(&ip))
    }

    /// The client address of a request whose connection peer is `peer` and whose
    /// `X-Forwarded-For` fields are `forwarded_for` (`None` for a field that is not visible
    /// ASCII). Forge's client-address middleware calls this once per request; products read
    /// the result from the request (`aster_forge_middleware::client_ip`), not from here.
    ///
    /// - A peer that is not a trusted proxy is the client; its headers are ignored.
    /// - Behind a trusted peer the chain is walked from the right, skipping trusted hops; the
    ///   first untrusted hop is the client. A non-text, blank or malformed field, or a chain of
    ///   trusted hops only, leaves the peer.
    /// - Without a peer (a Unix socket) the client is `127.0.0.1`, whatever the headers say:
    ///   every such request shares one rate-limit bucket with real loopback clients.
    #[must_use]
    pub fn client_address<'a>(
        &self,
        peer: Option<IpAddr>,
        forwarded_for: impl IntoIterator<Item = Option<&'a str>>,
    ) -> ClientAddress {
        let (ip, source) = match peer {
            Some(peer) => resolve(forwarded_for, peer, self),
            None => (MISSING_PEER, ClientIpSource::MissingPeer),
        };
        aster_forge_logging::trace!(source = source.as_str(), "client address resolved");
        ClientAddress(ip)
    }
}

/// The client a request comes from, resolved once per request from the trusted proxies given
/// at startup ([`TrustedProxies::client_address`]). It is the only address Forge's login backoff,
/// rate limits and audits accept, so a forwarding header from an untrusted peer can never reach
/// them. There is no constructor from a bare `IpAddr`.
///
/// `Display` writes the address for storage (an audit row); `Debug` hides it, so a `?` field in
/// a log event does not record it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientAddress(IpAddr);

impl ClientAddress {
    /// The address.
    #[must_use]
    pub const fn ip(self) -> IpAddr {
        self.0
    }
}

impl std::fmt::Debug for ClientAddress {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ClientAddress(..)")
    }
}

impl std::fmt::Display for ClientAddress {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The client of a request without a connection peer.
const MISSING_PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// Which rule picked the client, for the TRACE event (never the address itself).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientIpSource {
    /// The direct peer is not a trusted proxy.
    Peer,
    /// A trusted proxy's `X-Forwarded-For` chain named the client.
    ForwardedFor,
    /// A trusted proxy sent no usable chain (missing, malformed or entirely trusted).
    PeerFallback,
    /// The connection has no peer.
    MissingPeer,
}

impl ClientIpSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Peer => "peer",
            Self::ForwardedFor => "forwarded_for",
            Self::PeerFallback => "peer_fallback",
            Self::MissingPeer => "missing_peer",
        }
    }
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
    let ip = real_ip_from_forwarded_for(Some(&chain), peer, trusted);
    // A hop equal to the trusted peer is itself trusted and skipped, so only a fallback returns
    // the peer.
    let source = if ip == peer {
        ClientIpSource::PeerFallback
    } else {
        ClientIpSource::ForwardedFor
    };
    (ip, source)
}

/// A trusted proxy entry that is not an IP address or CIDR network. Positions count from 1; the
/// entry itself is never included.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TrustedProxyError {
    /// The entry is empty or only whitespace.
    #[error("trusted proxy entry {position} is empty")]
    Empty {
        /// The entry's position in the list, from 1.
        position: usize,
    },
    /// The entry contains `/` but is not a CIDR network.
    #[error(
        "trusted proxy entry {position} is not a CIDR network such as 10.0.0.0/8 or 2001:db8::/32"
    )]
    InvalidNetwork {
        /// The entry's position in the list, from 1.
        position: usize,
    },
    /// The entry has no `/` and is not an IP address.
    #[error(
        "trusted proxy entry {position} is not an IP address such as 192.0.2.1, or a CIDR \
         network such as 10.0.0.0/8"
    )]
    InvalidAddress {
        /// The entry's position in the list, from 1.
        position: usize,
    },
}

fn parse_entry(position: usize, entry: &str) -> Result<IpNet, TrustedProxyError> {
    if entry.trim().is_empty() {
        return Err(TrustedProxyError::Empty { position });
    }
    if entry.contains('/') {
        #[expect(
            clippy::map_err_ignore,
            reason = "`AddrParseError` and `ipnet`'s parse error only say the text is not an \
                      address or network, which the variant states with its position"
        )]
        entry
            .parse::<IpNet>()
            .map_err(|_| TrustedProxyError::InvalidNetwork { position })
    } else {
        #[expect(
            clippy::map_err_ignore,
            reason = "`AddrParseError` and `ipnet`'s parse error only say the text is not an \
                      address or network, which the variant states with its position"
        )]
        entry
            .parse::<IpAddr>()
            .map(IpNet::from)
            .map_err(|_| TrustedProxyError::InvalidAddress { position })
    }
}

/// Serializes as the list of entries: a single-address network as the bare address, so a
/// configured `192.0.2.1` round-trips unchanged.
#[cfg(feature = "serde")]
impl serde::Serialize for TrustedProxies {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|net| {
            if net.prefix_len() == net.max_prefix_len() {
                net.addr().to_string()
            } else {
                net.to_string()
            }
        }))
    }
}

/// Deserializes from a list of strings and validates like [`TrustedProxies::parse`], so an invalid
/// entry fails the configuration load.
#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for TrustedProxies {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = <Vec<String> as serde::Deserialize>::deserialize(deserializer)?;
        Self::parse(&entries).map_err(serde::de::Error::custom)
    }
}

/// Returns the client IP from `X-Forwarded-For`, or the direct peer address when
/// the peer is not a trusted proxy or the chain carries no trustworthy client.
///
/// The chain is walked from the right (the address closest to `peer`, which
/// trusted proxies append on the left of their own hop) towards the left,
/// skipping every address inside the trusted set. The first untrusted address
/// is the client as attested by the trusted proxies; everything further to its
/// left is client-supplied and must never win. Without this right-to-left walk
/// a client behind one untrusted proxy could plant an arbitrary address.
fn real_ip_from_forwarded_for(
    x_forwarded_for: Option<&str>,
    peer: IpAddr,
    trusted: &TrustedProxies,
) -> IpAddr {
    if !trusted.contains(peer) {
        return peer;
    }
    let Some(forwarded) = x_forwarded_for else {
        return peer;
    };
    for entry in forwarded.split(',').rev() {
        let Some(ip) = parse_forwarded_ip(entry) else {
            // Malformed entries are client-controlled noise: stop trusting the
            // remainder of the chain and fall back to the direct peer.
            return peer;
        };
        if !trusted.contains(ip) {
            return ip;
        }
    }
    // Every entry was a trusted proxy (or the header was empty): the client is
    // the direct peer we already attested.
    peer
}

fn parse_forwarded_ip(value: &str) -> Option<IpAddr> {
    let value = value.trim();
    value
        .parse::<IpAddr>()
        .or_else(|_| value.parse::<SocketAddr>().map(|address| address.ip()))
        .ok()
}

#[cfg(test)]
mod tests;
