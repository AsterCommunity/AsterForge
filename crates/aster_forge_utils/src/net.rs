//! Network address helpers.
//!
//! The module centralizes small network parsing rules shared by Aster services: loopback host
//! detection, the validated trusted proxy list ([`TrustedProxies`]), and the one resolved client
//! address of a request ([`ClientAddress`]).
//! The framework adapters live in `aster_forge_middleware::client_ip`; this module accepts plain strings and
//! standard address types so it remains independent of Actix, Axum, or Hyper.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ipnet::IpNet;

use crate::url::RequestOrigin;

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
/// proxy. Clones share the parsed list, and the one-time warning of
/// [`Self::warn_untrusted_forwarding`]; equality compares the list only.
#[derive(Clone, Default)]
pub struct TrustedProxies(Arc<Parsed>);

/// What the clones of one [`TrustedProxies`] share.
#[derive(Default)]
struct Parsed {
    nets: Box<[IpNet]>,
    /// Set by the first [`TrustedProxies::warn_untrusted_forwarding`] that warned.
    untrusted_forwarding_warned: AtomicBool,
}

impl PartialEq for TrustedProxies {
    fn eq(&self, other: &Self) -> bool {
        self.0.nets == other.0.nets
    }
}

impl Eq for TrustedProxies {}

impl std::fmt::Debug for TrustedProxies {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("TrustedProxies")
            .field(&self.0.nets)
            .finish()
    }
}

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
            .collect::<Result<Box<[IpNet]>, _>>()
            .map(|nets| {
                Self(Arc::new(Parsed {
                    nets,
                    untrusted_forwarding_warned: AtomicBool::new(false),
                }))
            })
    }

    /// Returns whether `ip` lies in one of the trusted networks. An IPv4-mapped IPv6 address
    /// (`::ffff:10.0.0.5`) is compared as the IPv4 address it maps (#748).
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.0.nets.iter().any(|net| net.contains(&ip))
    }

    /// The client address of a request whose connection peer is `peer` and whose
    /// `X-Forwarded-For` fields are `forwarded_for` (`None` for a field that is not visible
    /// ASCII). `peer` must be the connection's peer, never a header. Forge's client-address
    /// middleware calls this once per request; products read the result from the request
    /// (`aster_forge_middleware::client_ip`), not from here.
    ///
    /// The peer and every hop are compared and returned in canonical form (#748): a dual-stack
    /// listener reports an IPv4 client or proxy as an IPv4-mapped IPv6 address
    /// (`::ffff:10.0.0.5`), which is read as the IPv4 address it maps, so it matches an IPv4
    /// entry and the [`ClientAddress`] is the same whichever socket the request came through.
    ///
    /// - A peer that is not a trusted proxy is the client; its headers are ignored.
    /// - Behind a trusted peer the chain is walked from the right, skipping trusted hops; the
    ///   first untrusted hop is the client. A non-text, blank or malformed field, or a chain of
    ///   trusted hops only, leaves the peer.
    #[must_use]
    pub fn client_address<'a>(
        &self,
        peer: IpAddr,
        forwarded_for: impl IntoIterator<Item = Option<&'a str>>,
    ) -> ClientAddress {
        let (ip, source) = resolve(forwarded_for, peer, self);
        aster_forge_logging::trace!(source = source.as_str(), "client address resolved");
        ClientAddress(ip)
    }

    /// The origin of a request whose connection peer is `peer`, from what it says about its
    /// origin (`fields`). The forwarded fields count only from a trusted peer, as for
    /// [`Self::client_address`], and then only their last entry (the one the nearest proxy
    /// wrote); from any other peer they are ignored, so a client can't present an origin its
    /// connection doesn't have. Forge's client-address middleware calls this once per request,
    /// next to [`Self::client_address`]; products read the result from the request.
    #[must_use]
    pub fn request_origin(&self, peer: IpAddr, fields: OriginFields<'_>) -> RequestOrigin {
        let (scheme, host) = if self.contains(peer) {
            (
                last_entry(fields.forwarded_proto).unwrap_or(fields.scheme.as_str()),
                last_entry(fields.forwarded_host).or(fields.host),
            )
        } else {
            (fields.scheme.as_str(), fields.host)
        };
        RequestOrigin::of(scheme, host)
    }

    /// The client-address middleware's diagnostic hook (`aster_forge_middleware::client_ip`
    /// calls it once per request; nothing else should): a WARN, logged once for this list and
    /// its clones, the first time a request from a `peer` that is not a trusted proxy carries
    /// forwarding headers. `header_names` are the names of the forwarding headers the request
    /// carries (`x-forwarded-for`, `forwarded`, ...), never their values.
    /// Only the direct peer is checked: behind a trusted proxy, a hop in front of it that is
    /// missing from the list (a CDN in front of the operator's nginx) is not detected.
    ///
    /// Such headers are ignored ([`Self::client_address`], [`Self::request_origin`]) and the
    /// client address is the peer. That is right when a client sends them itself, and wrong
    /// behind a reverse proxy or CDN missing from `trusted_proxies`: every client then shares
    /// the proxy's address and its rate-limit bucket. The warning names the setting, the header
    /// names, and the peer's class only (loopback, private or public, and its IP version):
    /// a client address is never logged. A loopback or private peer is usually the operator's
    /// own proxy or container gateway; a public one, a CDN whose ranges are missing. It also
    /// says that `Forwarded` is never read, for a proxy that sends only that header.
    ///
    /// After the warning, or for a trusted `peer`, `header_names` is not iterated.
    pub fn warn_untrusted_forwarding(
        &self,
        peer: IpAddr,
        header_names: impl IntoIterator<Item = &'static str>,
    ) {
        let warned = &self.0.untrusted_forwarding_warned;
        if warned.load(Ordering::Relaxed) || self.contains(peer) {
            return;
        }
        let mut header_names = header_names.into_iter().peekable();
        if header_names.peek().is_none() || warned.swap(true, Ordering::Relaxed) {
            return;
        }
        let peer = peer.to_canonical();
        aster_forge_logging::warn!(
            peer_scope = PeerScope::of(peer).as_str(),
            peer_ip_version = if peer.is_ipv4() { "v4" } else { "v6" },
            forwarding_header_list = %header_names.collect::<Vec<_>>().join(", "),
            "a peer outside trusted_proxies sent forwarding headers; they are ignored and the client address is the peer. Behind a reverse proxy or CDN, add its addresses to trusted_proxies and have it send X-Forwarded-For (Forwarded is never read); logged once"
        );
    }
}

/// Whether `ip` is in the RFC 6598 shared address space, `100.64.0.0/10`
/// (`Ipv4Addr::is_shared` is unstable).
const fn is_shared(ip: std::net::Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    first == 100 && second & 0b1100_0000 == 0b0100_0000
}

/// The class of a peer's address, the only thing [`TrustedProxies::warn_untrusted_forwarding`]
/// logs about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeerScope {
    /// `127.0.0.0/8`, `::1`.
    Loopback,
    /// RFC 1918, RFC 6598 shared (`100.64.0.0/10`: carrier-grade NAT, some cloud load balancers),
    /// IPv6 unique local (`fc00::/7`), or link-local (`169.254.0.0/16`, `fe80::/10`).
    Private,
    /// Anything else.
    Public,
}

impl PeerScope {
    /// `ip` in canonical form (an IPv4-mapped address as its IPv4 address).
    fn of(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(ip) if ip.is_loopback() => Self::Loopback,
            IpAddr::V4(ip) if ip.is_private() || ip.is_link_local() || is_shared(ip) => {
                Self::Private
            }
            IpAddr::V6(ip) if ip.is_loopback() => Self::Loopback,
            IpAddr::V6(ip) if ip.is_unique_local() || ip.is_unicast_link_local() => Self::Private,
            IpAddr::V4(_) | IpAddr::V6(_) => Self::Public,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Loopback => "loopback",
            Self::Private => "private",
            Self::Public => "public",
        }
    }
}

/// The scheme a server's listener speaks: [`Self::Https`] when the server terminates TLS itself
/// (behind a TLS-terminating proxy it speaks [`Self::Http`], and the proxy's
/// `X-Forwarded-Proto` names the client's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    /// Plain HTTP.
    Http,
    /// HTTP over TLS.
    Https,
}

impl Scheme {
    /// `http` or `https`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
}

/// What a request says about its origin, as the server read it, for
/// [`TrustedProxies::request_origin`]: the connection's scheme and `Host`, and a proxy's last
/// forwarded fields (`None` when absent or not text).
#[derive(Clone, Copy, Debug)]
pub struct OriginFields<'a> {
    /// The connection's scheme (never a header).
    pub scheme: Scheme,
    /// The `Host` header, or the HTTP/2 `:authority`.
    pub host: Option<&'a str>,
    /// The last `X-Forwarded-Proto` field.
    pub forwarded_proto: Option<&'a str>,
    /// The last `X-Forwarded-Host` field.
    pub forwarded_host: Option<&'a str>,
}

/// The last comma-separated entry of a forwarded `field`, trimmed; `None` when blank.
fn last_entry(field: Option<&str>) -> Option<&str> {
    field
        .and_then(|value| value.rsplit(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The client a request comes from, resolved once per request from the trusted proxies given
/// at startup. It is the only address Forge's login backoff, rate limits and audits accept, so a
/// forwarding header from an untrusted peer can never reach them. The only entry is the resolver,
/// [`TrustedProxies::client_address`], whose `peer` must be the connection's peer.
///
/// `Debug` hides the address, so a `?` field in a log event does not record it; an audit row
/// stores `ip().to_string()`.
#[derive(Clone, Copy)]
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

/// Which rule picked the client, for the TRACE event (never the address itself).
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

fn resolve<'a>(
    forwarded_for: impl IntoIterator<Item = Option<&'a str>>,
    peer: IpAddr,
    trusted: &TrustedProxies,
) -> (IpAddr, ClientIpSource) {
    let peer = peer.to_canonical();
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
    /// The entry is an IPv4-mapped IPv6 address or a network inside `::ffff:0:0/96`. Peers and
    /// hops are compared as the IPv4 addresses they map (#748), so such an entry would never
    /// match: write it as IPv4 (`::ffff:10.0.0.5` as `10.0.0.5`, `::ffff:10.0.0.0/104` as
    /// `10.0.0.0/8`).
    #[error(
        "trusted proxy entry {position} is an IPv4-mapped IPv6 address or network; write it as \
         IPv4, such as 10.0.0.5 or 10.0.0.0/8"
    )]
    Ipv4Mapped {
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
    let net = parse_net(position, entry)?;
    match net {
        // Inside `::ffff:0:0/96` only mapped addresses match, and none is ever compared.
        IpNet::V6(v6) if v6.prefix_len() >= 96 && v6.network().to_ipv4_mapped().is_some() => {
            Err(TrustedProxyError::Ipv4Mapped { position })
        }
        IpNet::V4(_) | IpNet::V6(_) => Ok(net),
    }
}

fn parse_net(position: usize, entry: &str) -> Result<IpNet, TrustedProxyError> {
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
        serializer.collect_seq(self.0.nets.iter().map(|net| {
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
        .map(|ip| ip.to_canonical())
}

#[cfg(test)]
mod tests;
