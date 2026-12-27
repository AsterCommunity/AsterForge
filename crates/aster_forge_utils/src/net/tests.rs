#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::net::IpAddr;

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

use super::{
    ClientIpSource, TrustedProxies, TrustedProxyError, is_loopback_host,
    real_ip_from_forwarded_for, resolve,
};

fn proxies(entries: &[&str]) -> TrustedProxies {
    TrustedProxies::parse(entries).unwrap()
}

fn refused(entries: &[&str]) -> TrustedProxyError {
    TrustedProxies::parse(entries).expect_err("entries must be refused")
}

fn ip(value: &str) -> IpAddr {
    value.parse().unwrap()
}

#[test]
fn detects_loopback_hosts() {
    assert!(is_loopback_host("localhost"));
    assert!(is_loopback_host("LOCALHOST"));
    assert!(is_loopback_host("127.0.0.1"));
    assert!(is_loopback_host("127.0.0.2"));
    assert!(is_loopback_host("::1"));
    assert!(is_loopback_host("[::1]"));

    assert!(!is_loopback_host("example.com"));
    assert!(!is_loopback_host("0.0.0.0"));
    assert!(!is_loopback_host("192.168.1.10"));
}

#[test]
fn parse_accepts_cidr_networks_and_single_addresses() {
    let trusted = proxies(&["10.0.0.0/8", "192.168.1.1", "2001:db8::/32", "::1"]);

    assert!(trusted.contains(ip("10.0.0.5")));
    assert!(trusted.contains(ip("10.255.255.255")));
    assert!(trusted.contains(ip("192.168.1.1")));
    assert!(trusted.contains(ip("2001:db8::7")));
    assert!(trusted.contains(ip("::1")));

    assert!(!trusted.contains(ip("11.0.0.0")));
    assert!(!trusted.contains(ip("192.168.1.2")));
    assert!(!trusted.contains(ip("2001:db9::1")));
    assert!(!trusted.contains(ip("203.0.113.1")));
}

#[test]
fn an_empty_list_and_the_default_trust_no_proxy() {
    let empty: [&str; 0] = [];
    let parsed = TrustedProxies::parse(&empty).unwrap();

    assert_eq!(parsed, TrustedProxies::default());
    assert!(!parsed.contains(ip("127.0.0.1")));
    assert!(!parsed.contains(ip("::1")));
}

#[test]
fn without_trusted_proxies_forwarded_headers_are_ignored() {
    let peer = ip("10.0.0.5");

    assert_eq!(
        real_ip_from_forwarded_for(Some("203.0.113.10"), peer, &TrustedProxies::default()),
        peer
    );
}

#[test]
fn parse_refuses_an_invalid_cidr_network() {
    for entry in [
        "10.0.0.0/33",
        "2001:db8::/129",
        "10.0.0.0/",
        "/8",
        "10.0.0.0/8/8",
        "10.0.0.0/-1",
        "proxy.internal/8",
    ] {
        assert_eq!(
            refused(&[entry]),
            TrustedProxyError::InvalidNetwork { position: 1 },
            "{entry}"
        );
    }
}

#[test]
fn parse_refuses_an_invalid_ip_address() {
    for entry in [
        "not-a-proxy",
        "10.0.0.256",
        "10.0.0",
        "localhost",
        "[::1]",
        "10.0.0.1:443",
        " 10.0.0.1",
        "10.0.0.1 ",
    ] {
        assert_eq!(
            refused(&[entry]),
            TrustedProxyError::InvalidAddress { position: 1 },
            "{entry:?}"
        );
    }
}

#[test]
fn parse_refuses_an_empty_entry() {
    for entry in ["", " ", "\t"] {
        assert_eq!(
            refused(&[entry]),
            TrustedProxyError::Empty { position: 1 },
            "{entry:?}"
        );
    }
}

#[test]
fn one_invalid_entry_among_valid_ones_refuses_the_whole_list() {
    assert_eq!(
        refused(&["10.0.0.0/8", "192.168.1.1", "10.0.0.0/33", "2001:db8::/32"]),
        TrustedProxyError::InvalidNetwork { position: 3 }
    );
    assert_eq!(
        refused(&["10.0.0.0/8", ""]),
        TrustedProxyError::Empty { position: 2 }
    );
    // The first invalid entry is reported.
    assert_eq!(
        refused(&["10.0.0.0/8", "not-a-proxy", "10.0.0.0/33"]),
        TrustedProxyError::InvalidAddress { position: 2 }
    );
}

#[test]
fn errors_name_the_position_but_never_the_entry() {
    assert_eq!(
        refused(&["10.0.0.0/8", "10.0.0.0/33"]).to_string(),
        "trusted proxy entry 2 is not a CIDR network such as 10.0.0.0/8 or 2001:db8::/32"
    );
    assert_eq!(
        refused(&["not-a-proxy"]).to_string(),
        "trusted proxy entry 1 is not an IP address such as 192.0.2.1, a CIDR network such as \
         10.0.0.0/8, or the keyword private"
    );
    assert_eq!(
        refused(&["10.0.0.0/8", "192.0.2.1", " "]).to_string(),
        "trusted proxy entry 3 is empty"
    );
}

#[test]
fn parse_accepts_the_private_preset_keyword() {
    let trusted = proxies(&["private"]);

    for inside in [
        "10.0.0.0",
        "10.255.255.255",
        "172.16.0.0",
        "172.31.255.255",
        "192.168.0.0",
        "192.168.255.255",
        "100.64.0.0",
        "100.64.0.37",
        "100.127.255.254",
        "fc00::1",
        "fd12::1",
        "fdff:ffff::1",
        "::ffff:10.0.0.5",
    ] {
        assert!(trusted.contains(ip(inside)), "{inside}");
    }
    for outside in [
        "9.255.255.255",
        "11.0.0.0",
        "172.15.255.255",
        "172.32.0.0",
        "192.167.255.255",
        "192.169.0.0",
        "100.63.255.255",
        "100.128.0.0",
        "203.0.113.1",
        "fbff:ffff::1",
        "fe00::1",
        "2001:db8::1",
        "::1",
        "127.0.0.1",
    ] {
        assert!(!trusted.contains(ip(outside)), "{outside}");
    }
    // Opt-in only: the default keeps trusting no proxy.
    assert!(!TrustedProxies::default().contains(ip("10.0.0.1")));
    assert!(!TrustedProxies::default().contains(ip("fd12::1")));
}

#[test]
fn the_private_preset_combines_with_networks_outside_it() {
    let trusted = proxies(&["private", "203.0.113.10", "2001:db8::/32", "10.0.0.0/7"]);

    assert!(trusted.contains(ip("100.64.0.37")));
    assert!(trusted.contains(ip("fd12::1")));
    assert!(trusted.contains(ip("203.0.113.10")));
    assert!(trusted.contains(ip("2001:db8::1")));
    // A network wider than a preset network is not covered by it and stays accepted.
    assert!(trusted.contains(ip("11.0.0.1")));
    assert!(!trusted.contains(ip("203.0.113.11")));
}

#[test]
fn the_private_preset_refuses_entries_it_covers() {
    for covered in [
        "10.0.0.0/8",
        "10.1.0.0/16",
        "10.1.2.3",
        "172.16.0.0/12",
        "172.20.1.1",
        "192.168.1.0/24",
        "192.168.1.1",
        "100.64.0.0/10",
        "100.100.1.1",
        "fc00::/7",
        "fd12::/16",
        "fd12::1",
    ] {
        assert_eq!(
            refused(&["private", covered]),
            TrustedProxyError::CoveredByPreset { position: 2 },
            "{covered}"
        );
        assert_eq!(
            refused(&[covered, "private"]),
            TrustedProxyError::CoveredByPreset { position: 1 },
            "{covered}"
        );
    }
    assert_eq!(
        refused(&["private", "private"]),
        TrustedProxyError::CoveredByPreset { position: 2 }
    );
    assert_eq!(
        refused(&["private", "10.0.0.0/8"]).to_string(),
        "trusted proxy entry 2 is covered by the private preset"
    );
    // The first offending entry wins over later invalid ones.
    assert_eq!(
        refused(&["private", "10.0.0.0/8", "not-a-proxy"]),
        TrustedProxyError::CoveredByPreset { position: 2 }
    );
    // An invalid entry still refuses the whole list next to the keyword.
    assert_eq!(
        refused(&["private", "not-a-proxy"]),
        TrustedProxyError::InvalidAddress { position: 2 }
    );
    // The keyword is exact: case and surrounding whitespace are not accepted.
    assert_eq!(
        refused(&["PRIVATE"]),
        TrustedProxyError::InvalidAddress { position: 1 }
    );
    assert_eq!(
        refused(&[" private"]),
        TrustedProxyError::InvalidAddress { position: 1 }
    );
}

#[test]
fn parse_accepts_owned_strings() {
    let configured = vec!["10.0.0.0/8".to_owned()];

    assert!(
        TrustedProxies::parse(&configured)
            .unwrap()
            .contains(ip("10.1.2.3"))
    );
}

#[test]
fn real_ip_walks_the_chain_right_to_left_and_stops_at_the_first_untrusted_hop() {
    let trusted = proxies(&["10.0.0.0/8"]);
    let peer = "10.0.0.5".parse::<IpAddr>().unwrap();

    // client -> proxy(198.51.100.2) -> trusted(10.0.0.5): the proxied
    // client address 198.51.100.2 is the first untrusted hop from the
    // right; the leftmost 203.0.113.10 is client-supplied and must lose.
    assert_eq!(
        real_ip_from_forwarded_for(Some("203.0.113.10, 198.51.100.2"), peer, &trusted,),
        "198.51.100.2".parse::<IpAddr>().unwrap()
    );

    // client -> trusted proxy only: the sole entry is the real client.
    assert_eq!(
        real_ip_from_forwarded_for(Some("203.0.113.10"), peer, &trusted,),
        "203.0.113.10".parse::<IpAddr>().unwrap()
    );

    // a spoofed client-supplied chain must not overwrite the attested hop
    assert_eq!(
        real_ip_from_forwarded_for(Some("6.6.6.6, 203.0.113.10"), peer, &trusted,),
        "203.0.113.10".parse::<IpAddr>().unwrap()
    );
}

#[test]
fn real_ip_accepts_forwarded_socket_address_forms() {
    let trusted = proxies(&["10.0.0.0/8"]);
    let peer = "10.0.0.5".parse::<IpAddr>().unwrap();

    assert_eq!(
        real_ip_from_forwarded_for(Some("203.0.113.10:54321, 10.0.0.5"), peer, &trusted),
        "203.0.113.10".parse::<IpAddr>().unwrap()
    );
    assert_eq!(
        real_ip_from_forwarded_for(Some("[2001:db8::1]:443, 10.0.0.5"), peer, &trusted),
        "2001:db8::1".parse::<IpAddr>().unwrap()
    );
}

#[test]
fn real_ip_stops_at_malformed_entries_and_falls_back_to_peer() {
    let trusted = proxies(&["10.0.0.0/8"]);
    let peer = "10.0.0.5".parse::<IpAddr>().unwrap();

    // a malformed hop to the right of the client invalidates the chain:
    // trust cannot skip past unparseable entries.
    assert_eq!(
        real_ip_from_forwarded_for(Some("203.0.113.10, not-an-ip, 10.0.0.9"), peer, &trusted,),
        peer
    );
    assert_eq!(real_ip_from_forwarded_for(None, peer, &trusted), peer);
    assert_eq!(real_ip_from_forwarded_for(Some(""), peer, &trusted), peer);
}

#[test]
fn real_ip_falls_back_to_peer_for_invalid_or_missing_xff() {
    let trusted = proxies(&["10.0.0.0/8"]);
    let peer = "10.0.0.5".parse::<IpAddr>().unwrap();

    assert_eq!(
        real_ip_from_forwarded_for(Some("not-an-ip"), peer, &trusted),
        peer
    );
    assert_eq!(real_ip_from_forwarded_for(None, peer, &trusted), peer);
}

#[cfg(feature = "serde")]
mod serde {
    use super::{TrustedProxies, ip, proxies};

    #[derive(Debug, serde::Deserialize)]
    struct NetworkTrustConfig {
        #[serde(default)]
        trusted_proxies: TrustedProxies,
    }

    #[test]
    fn round_trips_as_the_configured_entries() {
        let trusted = proxies(&["10.0.0.0/8", "192.0.2.1", "2001:db8::/32", "::1"]);
        let json = serde_json::to_string(&trusted).unwrap();

        assert_eq!(json, r#"["10.0.0.0/8","192.0.2.1","2001:db8::/32","::1"]"#);
        assert_eq!(
            serde_json::from_str::<TrustedProxies>(&json).unwrap(),
            trusted
        );
    }

    #[test]
    fn a_configuration_with_an_invalid_entry_fails_to_load() {
        let error = serde_json::from_str::<NetworkTrustConfig>(
            r#"{"trusted_proxies": ["10.0.0.0/8", "10.0.0.0/33"]}"#,
        )
        .expect_err("the configuration must be refused");

        assert!(
            error
                .to_string()
                .contains("trusted proxy entry 2 is not a CIDR network"),
            "{error}"
        );
        assert!(!error.to_string().contains("/33"), "{error}");
    }

    #[test]
    fn a_valid_or_absent_list_loads() {
        let loaded = serde_json::from_str::<NetworkTrustConfig>(
            r#"{"trusted_proxies": ["10.0.0.0/8", "192.0.2.1"]}"#,
        )
        .unwrap();
        assert!(loaded.trusted_proxies.contains(ip("10.1.2.3")));
        assert!(loaded.trusted_proxies.contains(ip("192.0.2.1")));

        let absent = serde_json::from_str::<NetworkTrustConfig>("{}").unwrap();
        assert_eq!(absent.trusted_proxies, TrustedProxies::default());
    }

    #[test]
    fn the_private_preset_keyword_loads_and_serializes_as_its_networks() {
        let loaded =
            serde_json::from_str::<NetworkTrustConfig>(r#"{"trusted_proxies": ["private"]}"#)
                .unwrap();
        assert!(loaded.trusted_proxies.contains(ip("100.64.0.37")));
        assert!(loaded.trusted_proxies.contains(ip("fd12::1")));
        assert!(loaded.trusted_proxies.contains(ip("10.0.0.1")));
        assert!(!loaded.trusted_proxies.contains(ip("203.0.113.1")));

        let json = serde_json::to_string(&loaded.trusted_proxies).unwrap();
        assert_eq!(
            json,
            r#"["10.0.0.0/8","172.16.0.0/12","192.168.0.0/16","100.64.0.0/10","fc00::/7"]"#
        );
        assert_eq!(
            serde_json::from_str::<TrustedProxies>(&json).unwrap(),
            loaded.trusted_proxies
        );
    }

    #[test]
    fn a_configuration_with_an_entry_covered_by_the_private_preset_fails_to_load() {
        let error = serde_json::from_str::<NetworkTrustConfig>(
            r#"{"trusted_proxies": ["private", "10.0.0.0/8"]}"#,
        )
        .expect_err("the configuration must be refused");

        assert!(
            error
                .to_string()
                .contains("trusted proxy entry 2 is covered by the private preset"),
            "{error}"
        );
    }

    #[test]
    fn a_value_that_is_not_a_list_of_strings_is_refused() {
        for json in ["\"10.0.0.0/8\"", "[42]", "null", "{}"] {
            assert!(
                serde_json::from_str::<TrustedProxies>(json).is_err(),
                "{json}"
            );
        }
    }
}

fn addr(value: &str) -> IpAddr {
    value.parse().unwrap()
}

#[test]
fn the_source_says_which_rule_picked_the_address() {
    let trusted = TrustedProxies::parse(&["10.0.0.0/8"]).unwrap();
    for (peer, values, expected, source) in [
        (
            "198.51.100.2",
            vec![Some("203.0.113.10")],
            "198.51.100.2",
            ClientIpSource::Peer,
        ),
        (
            "10.0.0.5",
            vec![Some("203.0.113.10, 10.0.0.9")],
            "203.0.113.10",
            ClientIpSource::ForwardedFor,
        ),
        (
            "10.0.0.5",
            vec![Some("203.0.113.10"), Some("10.0.0.9")],
            "203.0.113.10",
            ClientIpSource::ForwardedFor,
        ),
        ("10.0.0.5", vec![], "10.0.0.5", ClientIpSource::PeerFallback),
        (
            "10.0.0.5",
            vec![Some("10.0.0.8, 10.0.0.9")],
            "10.0.0.5",
            ClientIpSource::PeerFallback,
        ),
        (
            "10.0.0.5",
            vec![Some("not-an-ip")],
            "10.0.0.5",
            ClientIpSource::PeerFallback,
        ),
        (
            "10.0.0.5",
            vec![Some("203.0.113.10"), Some(" ")],
            "10.0.0.5",
            ClientIpSource::PeerFallback,
        ),
        (
            "10.0.0.5",
            vec![Some("203.0.113.10"), None],
            "10.0.0.5",
            ClientIpSource::PeerFallback,
        ),
    ] {
        assert_eq!(
            resolve(values.clone(), addr(peer), &trusted),
            (addr(expected), source),
            "peer={peer}, values={values:?}"
        );
    }
}

#[test]
fn the_trace_event_carries_the_source_and_never_an_address() {
    let trusted = proxies(&["10.0.0.0/8"]);
    let logs = CapturedLogs::new();
    let resolved =
        logs.capture(|| trusted.client_address(addr("10.0.0.5"), [Some("203.0.113.10")]));
    assert_eq!(resolved.ip(), addr("203.0.113.10"));

    let events = logs.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].level, Level::Trace);
    assert_eq!(events[0].field("source"), Some("forwarded_for"));
    let text = logs.text();
    assert!(!text.contains("203.0.113.10"));
    assert!(!text.contains("10.0.0.5"));
}

/// `Debug` hides the address from `?` log fields.
#[test]
fn debug_hides_the_address() {
    let resolved = proxies(&[]).client_address(addr("2001:db8::1"), []);
    assert_eq!(resolved.ip(), addr("2001:db8::1"));
    assert_eq!(format!("{resolved:?}"), "ClientAddress(..)");
}

/// A dual-stack listener reports IPv4 peers and hops as IPv4-mapped IPv6 addresses (#748): a
/// mapped peer matches an IPv4 entry and its chain is walked, a mapped hop is recognised as a
/// listed proxy, and the client is returned in canonical (IPv4) form.
#[test]
fn ipv4_mapped_peers_and_hops_are_read_as_ipv4() {
    let trusted = TrustedProxies::parse(&["10.0.0.0/8"]).unwrap();
    assert!(trusted.contains(addr("::ffff:10.0.0.5")));
    assert!(!trusted.contains(addr("::ffff:11.0.0.5")));
    for (peer, values, expected, source) in [
        // A mapped trusted peer: its chain names the client.
        (
            "::ffff:10.0.0.5",
            vec![Some("203.0.113.10")],
            "203.0.113.10",
            ClientIpSource::ForwardedFor,
        ),
        // A mapped trusted hop is skipped; the mapped client is returned as IPv4.
        (
            "10.0.0.5",
            vec![Some("::ffff:203.0.113.10, ::ffff:10.0.0.9")],
            "203.0.113.10",
            ClientIpSource::ForwardedFor,
        ),
        // The same in the socket-address form a proxy may append.
        (
            "10.0.0.5",
            vec![Some("[::ffff:203.0.113.10]:443, [::ffff:10.0.0.9]:80")],
            "203.0.113.10",
            ClientIpSource::ForwardedFor,
        ),
        // A chain of mapped trusted hops only leaves the peer, as IPv4.
        (
            "::ffff:10.0.0.5",
            vec![Some("::ffff:10.0.0.9")],
            "10.0.0.5",
            ClientIpSource::PeerFallback,
        ),
        // An untrusted mapped peer is the client, as IPv4; its headers are ignored.
        (
            "::ffff:198.51.100.2",
            vec![Some("203.0.113.10")],
            "198.51.100.2",
            ClientIpSource::Peer,
        ),
    ] {
        assert_eq!(
            resolve(values.clone(), addr(peer), &trusted),
            (addr(expected), source),
            "peer={peer}, values={values:?}"
        );
    }
    assert_eq!(
        trusted
            .client_address(addr("::ffff:10.0.0.5"), [Some("203.0.113.10")])
            .ip(),
        addr("203.0.113.10")
    );
    // A real IPv6 address is untouched.
    assert_eq!(
        trusted.client_address(addr("2001:db8::1"), []).ip(),
        addr("2001:db8::1")
    );
}

/// An entry inside `::ffff:0:0/96` would never match once peers and hops are read as IPv4, so
/// it is refused, naming its position; a wider IPv6 network that covers the mapped range stays
/// valid.
#[test]
fn parse_refuses_an_ipv4_mapped_entry() {
    for entry in [
        "::ffff:10.0.0.5",
        "::ffff:10.0.0.0/104",
        "::ffff:0:0/96",
        "::ffff:10.0.0.5/128",
    ] {
        assert_eq!(
            refused(&["10.0.0.0/8", entry]),
            TrustedProxyError::Ipv4Mapped { position: 2 },
            "{entry:?}"
        );
    }
    assert_eq!(
        refused(&["::ffff:10.0.0.5"]).to_string(),
        "trusted proxy entry 1 is an IPv4-mapped IPv6 address or network; write it as IPv4, \
         such as 10.0.0.5 or 10.0.0.0/8"
    );
    for entry in ["::/0", "::/95", "2001:db8::/32", "::1"] {
        assert!(TrustedProxies::parse(&[entry]).is_ok(), "{entry:?}");
    }
}

/// A request's origin: the connection's scheme and `Host`; a trusted proxy's last forwarded
/// proto and host instead; an untrusted peer's forwarded fields ignored.
#[test]
fn the_request_origin_trusts_forwarded_fields_only_from_a_trusted_peer() {
    use super::{OriginFields, Scheme};
    use crate::url::RequestOrigin;
    let trusted = proxies(&["10.0.0.0/8"]);
    let of = |scheme: &str, host: &str| RequestOrigin::of(scheme, Some(host));
    let fields = |scheme, host, forwarded_proto, forwarded_host| OriginFields {
        scheme,
        host,
        forwarded_proto,
        forwarded_host,
    };
    let client = ip("203.0.113.9");
    let proxy = ip("10.0.0.2");
    assert_eq!(
        trusted.request_origin(
            client,
            fields(Scheme::Https, Some("drive.example.com"), None, None)
        ),
        of("https", "drive.example.com")
    );
    assert_eq!(
        trusted.request_origin(
            client,
            fields(Scheme::Http, Some("drive.example.com"), None, None)
        ),
        of("http", "drive.example.com"),
        "the connection's scheme"
    );
    assert_eq!(
        trusted.request_origin(
            client,
            fields(
                Scheme::Https,
                Some("drive.example.com"),
                Some("http"),
                Some("lan.example.com")
            )
        ),
        of("https", "drive.example.com"),
        "a client's forwarded fields are ignored"
    );
    assert_eq!(
        trusted.request_origin(
            proxy,
            fields(
                Scheme::Http,
                Some("backend:8080"),
                Some("http, https"),
                Some("evil.example, drive.example.com")
            )
        ),
        of("https", "drive.example.com"),
        "behind a trusted proxy, the last entry of each"
    );
    assert_eq!(
        trusted.request_origin(
            proxy,
            fields(Scheme::Http, Some("drive.example.com"), Some(" "), None)
        ),
        of("http", "drive.example.com"),
        "a blank forwarded field leaves the connection's"
    );
    assert_eq!(
        trusted.request_origin(client, fields(Scheme::Https, None, None, None)),
        RequestOrigin::of("https", None),
        "no Host: no origin, the connection's scheme"
    );
    let unparsable = trusted.request_origin(
        proxy,
        fields(Scheme::Http, Some("not a host"), Some("https"), None),
    );
    assert_eq!(
        unparsable.scheme(),
        Some(Scheme::Https),
        "an unparsable Host keeps the trusted proxy's scheme"
    );
    assert!(!unparsable.is("https://not a host"));
    assert_eq!(
        trusted.request_origin(
            client,
            fields(Scheme::Https, Some("drive.example.com:443"), None, None)
        ),
        of("https", "drive.example.com"),
        "a default port is dropped"
    );
}

/// The WARN events of `action`.
fn warnings(action: impl FnOnce()) -> Vec<aster_forge_logging::test_support::CapturedEvent> {
    let logs = CapturedLogs::new();
    logs.capture(action);
    logs.events()
        .into_iter()
        .filter(|event| event.level == Level::Warn)
        .collect()
}

#[test]
fn untrusted_forwarding_warns_once_per_list_and_its_clones() {
    let trusted = proxies(&["10.0.0.0/8"]);
    let clone = trusted.clone();
    let events = warnings(|| {
        trusted.warn_untrusted_forwarding(ip("203.0.113.9"), ["x-forwarded-for", "forwarded"]);
        trusted.warn_untrusted_forwarding(ip("203.0.113.9"), ["x-forwarded-for"]);
        clone.warn_untrusted_forwarding(ip("198.51.100.2"), ["x-forwarded-host"]);
    });
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_eq!(
        event.field("forwarding_header_list"),
        Some("x-forwarded-for, forwarded")
    );
    assert_eq!(event.field("peer_scope"), Some("public"));
    assert_eq!(event.field("peer_ip_version"), Some("v4"));
    assert!(event.message.contains("trusted_proxies"), "{event:?}");
    assert!(event.message.contains("private"), "{event:?}");
    assert!(event.message.contains("request origin"), "{event:?}");
    assert!(!format!("{event:?}").contains("203.0.113.9"), "{event:?}");

    // Another list warns on its own, and equality still compares the entries only.
    let fresh = proxies(&["10.0.0.0/8"]);
    assert_eq!(fresh, trusted);
    let events = warnings(|| fresh.warn_untrusted_forwarding(ip("203.0.113.9"), ["forwarded"]));
    assert_eq!(events.len(), 1, "{events:?}");
}

#[test]
fn untrusted_forwarding_is_silent_for_a_trusted_peer_or_no_headers() {
    let trusted = proxies(&["10.0.0.0/8"]);
    let events = warnings(|| {
        trusted.warn_untrusted_forwarding(ip("10.0.0.5"), ["x-forwarded-for"]);
        trusted.warn_untrusted_forwarding(ip("::ffff:10.0.0.5"), ["x-forwarded-for"]);
        trusted.warn_untrusted_forwarding(ip("203.0.113.9"), []);
        TrustedProxies::default().warn_untrusted_forwarding(ip("203.0.113.9"), []);
    });
    assert!(events.is_empty(), "{events:?}");
    // Neither consumed the warning.
    let events = warnings(|| trusted.warn_untrusted_forwarding(ip("203.0.113.9"), ["forwarded"]));
    assert_eq!(events.len(), 1, "{events:?}");
}

#[test]
fn untrusted_forwarding_reads_no_header_after_the_warning() {
    let trusted = proxies(&["10.0.0.0/8"]);
    warnings(|| trusted.warn_untrusted_forwarding(ip("203.0.113.9"), ["forwarded"]));
    let unread =
        std::iter::from_fn(|| -> Option<&'static str> { panic!("headers read after the warning") });
    trusted.warn_untrusted_forwarding(ip("203.0.113.9"), unread);
}

#[test]
fn the_untrusted_forwarding_warning_names_the_peers_class_only() {
    for (peer, scope, version) in [
        ("127.0.0.1", "loopback", "v4"),
        ("::1", "loopback", "v6"),
        ("10.1.2.3", "private", "v4"),
        ("172.17.0.1", "private", "v4"),
        ("192.168.1.2", "private", "v4"),
        ("169.254.1.1", "private", "v4"),
        ("100.64.0.1", "private", "v4"),
        ("100.127.255.254", "private", "v4"),
        ("100.128.0.1", "public", "v4"),
        ("100.63.255.255", "public", "v4"),
        ("fd00::1", "private", "v6"),
        ("fe80::1", "private", "v6"),
        // An IPv4-mapped peer is classed as the IPv4 address it maps.
        ("::ffff:192.168.1.2", "private", "v4"),
        ("203.0.113.9", "public", "v4"),
        ("2001:db8::1", "public", "v6"),
    ] {
        let events = warnings(|| {
            TrustedProxies::default().warn_untrusted_forwarding(ip(peer), ["x-forwarded-for"]);
        });
        assert_eq!(events.len(), 1, "{peer}: {events:?}");
        assert_eq!(events[0].field("peer_scope"), Some(scope), "{peer}");
        assert_eq!(events[0].field("peer_ip_version"), Some(version), "{peer}");
        let logged = format!("{:?}", events[0]);
        assert!(!logged.contains(peer), "{peer}");
        assert!(
            !logged.contains(&ip(peer).to_canonical().to_string()),
            "{peer}"
        );
    }
}
