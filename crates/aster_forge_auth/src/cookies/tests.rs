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

/// Forge's own tests name their cookies with the prefix `aster-forge`, over HTTPS.
pub(crate) fn https() -> CookieTransport {
    CookieTransport::new(&origins(&["https://forge.example.com"]), "aster-forge").expect("a token")
}

/// As [`https`], over plain HTTP.
pub(crate) fn plain_http() -> CookieTransport {
    CookieTransport::new(&origins(&["http://forge.example.com"]), "aster-forge").expect("a token")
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
    let ygg = CookieTransport::new(&origins(&["https://ygg.example.com"]), "ygg").expect("a token");
    assert_eq!(
        ygg.render(&KIND.set(None, "v", FIVE_MINUTES)).as_str(),
        "__Host-ygg-test-kind=v; Max-Age=300; Path=/; HttpOnly; SameSite=Lax; Secure"
    );
    // Another product on the same host (cookies do not isolate by port) is not read.
    let headers = ["__Host-drive-test-kind=drive; __Host-ygg-test-kind=ygg"];
    assert_eq!(CookieHeaders::new(&headers, ygg).one(KIND), Some("ygg"));
    for prefix in ["", "a b", "a;b", "a=b", "ä"] {
        assert_eq!(
            CookieTransport::new(&origins(&["https://ygg.example.com"]), prefix),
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
fn the_transport_is_https_only_when_every_public_origin_is() {
    let secure = |list: &[&str]| {
        CookieTransport::new(&origins(list), "p")
            .expect("a token")
            .render(&KIND.set(None, "v", FIVE_MINUTES))
            .as_str()
            .ends_with("; Secure")
    };
    assert!(secure(&["https://a.example"]));
    assert!(secure(&["https://a.example", "https://b.example"]));
    assert!(
        !secure(&["https://a.example", "http://192.168.1.10:8080"]),
        "a Secure cookie is never sent to the plain-HTTP origin"
    );
    assert!(!secure(&["http://lan.box"]));
    assert!(
        !secure(&[]),
        "nothing configured yet: sign-in works either way"
    );
}
