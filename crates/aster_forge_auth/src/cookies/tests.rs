//! The cookie headers the assembler writes and the cookies a kind reads back.

use super::*;

const KIND: CookieKind = CookieKind::new("test-kind", Duration::from_mins(5));

#[test]
fn https_cookies_are_host_prefixed_and_secure() {
    let intent = KIND.set("abc", "secret");
    let set = CookieTransport::Https.render(&intent);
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
    let set = CookieTransport::PlainHttp.render(&KIND.set("abc", "secret"));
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
        values(CookieTransport::Https),
        ["one"],
        "only this kind, the __Host- prefix over HTTPS, with a suffix"
    );
    assert_eq!(values(CookieTransport::PlainHttp), ["plain"]);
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
    let found = CookieHeaders::new(&headers, CookieTransport::Https).of(KIND);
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
    let found = CookieHeaders::new(&headers, CookieTransport::Https).of(KIND);
    let [cookie] = found.as_slice() else {
        panic!("one cookie");
    };
    assert_eq!(
        CookieTransport::Https.render(&cookie.clear()).as_str(),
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
    let found = CookieHeaders::new(&headers, CookieTransport::Https).of(KIND);
    let values: Vec<&str> = found.iter().map(FoundCookie::value).collect();
    assert_eq!(values, ["a"]);
}
