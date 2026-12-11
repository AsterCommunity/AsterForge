#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use std::net::IpAddr;

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_utils::net::TrustedProxies;

use super::{ClientIpSource, real_ip, resolve};

fn ip(value: &str) -> IpAddr {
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
            resolve(values.clone(), ip(peer), &trusted),
            (ip(expected), source),
            "peer={peer}, values={values:?}"
        );
    }
}

#[test]
fn the_trace_event_carries_the_source_and_never_an_address() {
    let trusted = TrustedProxies::parse(&["10.0.0.0/8"]).unwrap();
    let logs = CapturedLogs::new();
    let resolved = logs.capture(|| real_ip([Some("203.0.113.10")], ip("10.0.0.5"), &trusted));
    assert_eq!(resolved, ip("203.0.113.10"));

    let events = logs.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].level, Level::Trace);
    assert_eq!(events[0].field("source"), Some("forwarded_for"));
    let text = logs.text();
    assert!(!text.contains("203.0.113.10"));
    assert!(!text.contains("10.0.0.5"));
}
