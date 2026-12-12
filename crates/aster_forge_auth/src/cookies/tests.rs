//! The cookie headers the assembler writes and the cookies a kind reads back.

use super::*;

const KIND: CookieKind = CookieKind::new("test-kind", Reach::Server);
/// The lifetime the tests set their cookies for.
const FIVE_MINUTES: Duration = Duration::from_mins(5);

/// The public origins setting of `list`.
fn origins(list: &[&str]) -> PublicSiteOrigins {
    let json = format!(
        "[{}]",
        list.iter()
            .map(|origin| format!("\"{origin}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    json.parse().expect("origins")
}

/// The origin of a request over `scheme` with the `Host` header `host`, as the client-address
/// middleware resolves it with no trusted proxy.
pub(crate) fn request_origin(scheme: net::Scheme, host: Option<&str>) -> RequestOrigin {
    net::TrustedProxies::default().request_origin(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 7)),
        net::OriginFields {
            scheme,
            host,
            forwarded_proto: None,
            forwarded_host: None,
        },
    )
}

/// The tests' prefix.
fn prefix() -> CookiePrefix {
    CookiePrefix::new("aster-forge").expect("a token")
}

/// Forge's own tests name their cookies with the prefix `aster-forge`, over HTTPS.
pub(crate) fn https() -> CookieTransport {
    CookieTransport::for_request(
        &request_origin(net::Scheme::Https, Some("forge.example.com")),
        &PublicSiteOrigins::default(),
        prefix(),
    )
}

/// As [`https`], over plain HTTP.
pub(crate) fn plain_http() -> CookieTransport {
    CookieTransport::for_request(
        &request_origin(net::Scheme::Http, Some("forge.example.com")),
        &PublicSiteOrigins::default(),
        prefix(),
    )
}

#[test]
fn https_cookies_are_host_prefixed_and_secure() {
    let intent = KIND.set(Some("abc"), "secret", FIVE_MINUTES);
    let set = https().render(&intent);
    assert_eq!(
        set.as_str(),
        "__Host-aster-forge-test-kind-abc=secret; Max-Age=300; Path=/; HttpOnly; SameSite=Lax; \
         Secure"
    );
    assert_eq!(
        format!("{set:?}"),
        "SetCookie(..)",
        "Debug hides the header"
    );
    assert!(
        !format!("{intent:?}").contains("secret"),
        "and the intent's value"
    );
}

#[test]
fn plain_http_cookies_have_neither() {
    let set = plain_http().render(&KIND.set(Some("abc"), "secret", FIVE_MINUTES));
    assert_eq!(
        set.as_str(),
        "aster-forge-test-kind-abc=secret; Max-Age=300; Path=/; HttpOnly; SameSite=Lax"
    );
}

#[test]
fn a_kind_reads_its_own_cookies_of_its_transport() {
    let header = "other=1; __Host-aster-forge-test-kind-a=one; aster-forge-test-kind-b=plain; \
                  __Host-aster-forge-test-kind-=empty; __Host-aster-forge-test-kindx-c=near; \
                  __Host-aster-forge-other-kind-d=other";
    let headers = [header];
    let values = |transport| {
        CookieHeaders::new(&headers, transport)
            .of(KIND)
            .iter()
            .map(|found| found.value().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        values(https()),
        ["one"],
        "only this kind, the __Host- prefix over HTTPS, with a suffix"
    );
    assert_eq!(values(plain_http()), ["plain"]);
}

#[test]
fn the_last_cookies_of_the_request_are_checked() {
    let header = (0..=MAX_COOKIES_CHECKED)
        .map(|index| format!("__Host-aster-forge-test-kind-{index}=v{index}"))
        .collect::<Vec<_>>()
        .join("; ");
    let (first, rest) = header.split_once("; ").expect("two parts");
    // Two header lines, in order: their cookies count in that order.
    let headers = [first, rest];
    let found = CookieHeaders::new(&headers, https()).of(KIND);
    let values: Vec<&str> = found.iter().map(FoundCookie::value).collect();
    assert_eq!(values.len(), MAX_COOKIES_CHECKED);
    assert_eq!(
        values.first(),
        Some(&"v1"),
        "the oldest beyond the bound is dropped"
    );
    assert_eq!(values.last(), Some(&"v8"), "the newest is checked");
}

#[test]
fn a_found_cookie_is_cleared_by_its_name() {
    let headers = ["__Host-aster-forge-test-kind-a=one"];
    let found = CookieHeaders::new(&headers, https()).of(KIND);
    let [cookie] = found.as_slice() else {
        panic!("one cookie");
    };
    assert_eq!(
        https().render(&cookie.clear()).as_str(),
        "__Host-aster-forge-test-kind-a=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax; Secure"
    );
}

#[test]
fn only_a_suffix_forge_could_write_is_read() {
    // A hostile name never reaches a clearing `Set-Cookie`: anything but `[0-9a-z]` is skipped.
    let headers = [
        "__Host-aster-forge-test-kind-ok1=a; __Host-aster-forge-test-kind-X=b; \
         __Host-aster-forge-test-kind-a\r\nb=c; __Host-aster-forge-test-kind-a,b=d; \
         __Host-aster-forge-test-kind-=e",
    ];
    let found = CookieHeaders::new(&headers, https()).of(KIND);
    let values: Vec<&str> = found.iter().map(FoundCookie::value).collect();
    assert_eq!(values, ["a"]);
}

#[test]
fn a_product_prefix_names_its_cookies_and_reads_only_them() {
    let ygg = CookieTransport::for_request(
        &request_origin(net::Scheme::Https, Some("ygg.example.com")),
        &PublicSiteOrigins::default(),
        CookiePrefix::new("ygg").expect("a token"),
    );
    assert_eq!(
        ygg.render(&KIND.set(None, "v", FIVE_MINUTES)).as_str(),
        "__Host-ygg-test-kind=v; Max-Age=300; Path=/; HttpOnly; SameSite=Lax; Secure"
    );
    // Another product on the same host (cookies do not isolate by port) is not read.
    let headers = ["__Host-drive-test-kind=drive; __Host-ygg-test-kind=ygg"];
    assert_eq!(CookieHeaders::new(&headers, ygg).one(KIND), Some("ygg"));
    for prefix in ["", "a b", "a;b", "a=b", "ä"] {
        assert_eq!(
            CookiePrefix::new(prefix),
            Err(CookiePrefixError),
            "{prefix:?}"
        );
    }
}

#[test]
fn a_script_readable_kind_is_not_http_only() {
    let csrf = CookieKind::new("csrf", Reach::Script);
    assert_eq!(
        https().render(&csrf.set(None, "t", FIVE_MINUTES)).as_str(),
        "__Host-aster-forge-csrf=t; Max-Age=300; Path=/; SameSite=Lax; Secure"
    );
    assert_eq!(
        plain_http().render(&csrf.clear(None)).as_str(),
        "aster-forge-csrf=; Max-Age=0; Path=/; SameSite=Lax"
    );
}

#[test]
fn a_response_with_cookies_is_not_stored() {
    let cookies = [
        KIND.set(Some("a"), "v", FIVE_MINUTES),
        KIND.clear(Some("b")),
    ];
    let headers = https().response_headers(&cookies);
    let names: Vec<&str> = headers.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, ["Set-Cookie", "Set-Cookie", "Cache-Control"]);
    assert_eq!(
        headers.last().map(|(_, value)| value.as_str()),
        Some(NO_STORE)
    );
}

#[test]
fn each_request_gets_the_attributes_of_the_origin_it_came_in_on() {
    let secure = |request: RequestOrigin, configured: &PublicSiteOrigins| {
        CookieTransport::for_request(&request, configured, prefix())
            .render(&KIND.set(None, "v", FIVE_MINUTES))
            .as_str()
            .to_owned()
    };
    // One install, an HTTPS and a LAN HTTP origin: each request its own attributes.
    let both = origins(&["https://drive.example.com", "http://192.168.1.10:8080"]);
    assert_eq!(
        secure(
            request_origin(net::Scheme::Https, Some("drive.example.com")),
            &both
        ),
        "__Host-aster-forge-test-kind=v; Max-Age=300; Path=/; HttpOnly; SameSite=Lax; Secure"
    );
    assert_eq!(
        secure(
            request_origin(net::Scheme::Http, Some("192.168.1.10:8080")),
            &both
        ),
        "aster-forge-test-kind=v; Max-Age=300; Path=/; HttpOnly; SameSite=Lax"
    );
    // A fresh install: the request's own scheme, never refused.
    let none = PublicSiteOrigins::default();
    assert!(
        secure(request_origin(net::Scheme::Https, Some("a.example")), &none).ends_with("Secure")
    );
    assert!(
        !secure(request_origin(net::Scheme::Http, Some("a.example")), &none).ends_with("Secure")
    );
    // Behind a TLS-terminating proxy: the listener is HTTP, the browser's scheme is HTTPS.
    let proxied = net::TrustedProxies::parse(&["10.0.0.0/8"])
        .expect("proxies")
        .request_origin(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2)),
            net::OriginFields {
                scheme: net::Scheme::Http,
                host: Some("internal:8080"),
                forwarded_proto: Some("https"),
                forwarded_host: Some("drive.example.com"),
            },
        );
    assert!(secure(proxied, &both).ends_with("Secure"));
    // No `Host`, or an unparsable one: still the connection's scheme, not a configured one.
    for host in [None, Some("not a host")] {
        assert!(
            !secure(request_origin(net::Scheme::Http, host), &both).ends_with("Secure"),
            "{host:?}"
        );
        assert!(
            secure(request_origin(net::Scheme::Https, host), &none).ends_with("Secure"),
            "{host:?}"
        );
    }
    // A trusted proxy's unknown scheme at an unconfigured host: plain.
    let unknown = net::TrustedProxies::parse(&["10.0.0.0/8"])
        .expect("proxies")
        .request_origin(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2)),
            net::OriginFields {
                scheme: net::Scheme::Http,
                host: Some("other.example"),
                forwarded_proto: Some("wss"),
                forwarded_host: None,
            },
        );
    assert!(!secure(unknown, &both).ends_with("Secure"));
}

#[test]
fn a_configured_host_keeps_its_scheme_whatever_the_request_reads_as() {
    let secure = |request: RequestOrigin, configured: &PublicSiteOrigins| {
        CookieTransport::for_request(&request, configured, prefix())
            .render(&KIND.set(None, "v", FIVE_MINUTES))
            .as_str()
            .to_owned()
    };
    let site = origins(&["https://drive.example.com"]);
    // TLS ended at a proxy outside the trusted list: its `X-Forwarded-Proto` is ignored and the
    // request reads as `http`, but its host is the configured `https` origin's.
    let untrusted_proxy = net::TrustedProxies::default().request_origin(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2)),
        net::OriginFields {
            scheme: net::Scheme::Http,
            host: Some("drive.example.com"),
            forwarded_proto: Some("https"),
            forwarded_host: None,
        },
    );
    assert_eq!(
        secure(untrusted_proxy, &site),
        "__Host-aster-forge-test-kind=v; Max-Age=300; Path=/; HttpOnly; SameSite=Lax; Secure"
    );
    // A real plain-HTTP visit to that host gets the same cookies, which its browser drops: the
    // misconfiguration shows as a failed sign-in instead of cookies that silently lose `Secure`.
    assert!(
        secure(
            request_origin(net::Scheme::Http, Some("drive.example.com")),
            &site
        )
        .starts_with("__Host-")
    );
    // The port is part of the host: another port is another origin, which takes its own scheme.
    assert!(
        !secure(
            request_origin(net::Scheme::Http, Some("drive.example.com:8080")),
            &site
        )
        .ends_with("Secure")
    );
    // An unmatched request takes its own scheme.
    assert!(
        !secure(
            request_origin(net::Scheme::Http, Some("192.168.1.10:8080")),
            &site
        )
        .ends_with("Secure")
    );
    // A host configured with both schemes: the request's own origin decides.
    let both = origins(&["https://drive.example.com", "http://drive.example.com"]);
    assert!(
        !secure(
            request_origin(net::Scheme::Http, Some("drive.example.com")),
            &both
        )
        .ends_with("Secure")
    );
    assert!(
        secure(
            request_origin(net::Scheme::Https, Some("drive.example.com")),
            &both
        )
        .ends_with("Secure")
    );
}

#[test]
fn a_cookie_set_on_one_origin_is_read_back_there_only() {
    let https_request = || request_origin(net::Scheme::Https, Some("drive.example.com"));
    let none = PublicSiteOrigins::default();
    let set = CookieTransport::for_request(&https_request(), &none, prefix()).render(&KIND.set(
        None,
        "v",
        FIVE_MINUTES,
    ));
    let pair = set
        .as_str()
        .split_once(';')
        .map(|(pair, _)| pair)
        .expect("a pair");
    let headers = [pair];
    let next = CookieTransport::for_request(&https_request(), &none, prefix());
    assert_eq!(CookieHeaders::new(&headers, next).one(KIND), Some("v"));
    let plain = CookieTransport::for_request(
        &request_origin(net::Scheme::Http, Some("drive.example.com")),
        &none,
        prefix(),
    );
    assert_eq!(
        CookieHeaders::new(&headers, plain).one(KIND),
        None,
        "the plain-HTTP origin's cookie is another cookie"
    );
}
