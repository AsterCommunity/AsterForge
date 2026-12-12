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
        "trusted proxy entry 1 is not an IP address such as 192.0.2.1, or a CIDR network such as \
         10.0.0.0/8"
    );
    assert_eq!(
        refused(&["10.0.0.0/8", "192.0.2.1", " "]).to_string(),
        "trusted proxy entry 3 is empty"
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
        logs.capture(|| trusted.client_address(Some(addr("10.0.0.5")), [Some("203.0.113.10")]));
    assert_eq!(resolved.ip(), addr("203.0.113.10"));

    let events = logs.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].level, Level::Trace);
    assert_eq!(events[0].field("source"), Some("forwarded_for"));
    let text = logs.text();
    assert!(!text.contains("203.0.113.10"));
    assert!(!text.contains("10.0.0.5"));
}

/// Without a peer the client is loopback, whatever the headers say; the source says so.
#[test]
fn a_request_without_a_peer_is_loopback_and_ignores_headers() {
    let trusted = proxies(&["0.0.0.0/0"]);
    let logs = CapturedLogs::new();
    let resolved = logs.capture(|| trusted.client_address(None, [Some("203.0.113.10")]));
    assert_eq!(resolved.ip(), addr("127.0.0.1"));
    assert_eq!(logs.events()[0].field("source"), Some("missing_peer"));
}

/// `Display` writes the address for storage; `Debug` hides it from `?` log fields.
#[test]
fn display_writes_the_address_and_debug_hides_it() {
    let resolved = proxies(&[]).client_address(Some(addr("2001:db8::1")), []);
    assert_eq!(resolved.to_string(), "2001:db8::1");
    assert_eq!(format!("{resolved:?}"), "ClientAddress(..)");
}
