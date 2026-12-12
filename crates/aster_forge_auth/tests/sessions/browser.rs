//! The browser's session transport (#734): the session's cookies as Forge sets them on both
//! transports, the checks of a cookie-authenticated request, a refresh from the cookie only, and a
//! sign-out that revokes the session with an expired access token (#732).

use std::sync::LazyLock;

use aster_forge_auth::browser::{
    BrowserAuth, BrowserRefresh, BrowserRefusal, BrowserRequest, BrowserSessions, SignOut,
    csrf_cookie_name,
};
use aster_forge_auth::cookies::{CookieIntent, CookiePrefix, CookieTransport};
use aster_forge_auth::sessions::{Refresh, RefreshRefusal};
use aster_forge_utils::net::{OriginFields, TrustedProxies};
use aster_forge_utils::url::{PublicSiteOrigins, RequestOrigin};

use super::*;

/// The product's own origin.
const OWN: &str = "https://forge.example.com";

/// How the tests' browsers reach the product.
#[derive(Clone, Copy, Debug)]
enum Scheme {
    Https,
    PlainHttp,
}

/// The origin of a request to `forge.example.com` over `scheme`, as the client-address middleware
/// resolves it.
fn origin_over(scheme: Scheme) -> RequestOrigin {
    TrustedProxies::default().request_origin(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 7)),
        OriginFields {
            scheme: match scheme {
                Scheme::Https => aster_forge_utils::net::Scheme::Https,
                Scheme::PlainHttp => aster_forge_utils::net::Scheme::Http,
            },
            host: Some("forge.example.com"),
            forwarded_proto: None,
            forwarded_host: None,
        },
    )
}

/// The HTTPS request's origin, which every request of these tests comes in on.
static HTTPS_ORIGIN: LazyLock<RequestOrigin> = LazyLock::new(|| origin_over(Scheme::Https));

/// The cookie transport of a request over `scheme`.
fn transport(scheme: Scheme) -> CookieTransport {
    CookieTransport::for_request(
        &origin_over(scheme),
        &configured(),
        CookiePrefix::new("aster-forge").expect("a token"),
    )
}

/// The product's public origins.
fn configured() -> PublicSiteOrigins {
    r#"["https://forge.example.com"]"#.parse().expect("origins")
}

/// The browser transport on the session store at `now`.
async fn browser_at(db: &DatabaseConnection, now: i64) -> BrowserSessions {
    BrowserSessions::new(sessions_at(db, now).await, configured())
}

/// A browser session of `account` issued at `now`: its cookies as the browser receives them.
async fn browser_session(
    db: &DatabaseConnection,
    browser: &BrowserSessions,
    account: &Account,
    now: i64,
) -> Vec<CookieIntent> {
    let (tokens, _) = live_session(db, account, now).await;
    let Refresh::Rotated(issued) = sessions_at(db, now)
        .await
        .refresh(&tokens.refresh_token, LIFETIMES)
        .await
        .expect("refresh")
    else {
        panic!("rotated");
    };
    browser.issue(issued).expect("cookies").cookies
}

/// The `Cookie` header a browser sends back for `cookies` (each `name=value`).
fn cookie_header(scheme: Scheme, cookies: &[CookieIntent]) -> String {
    cookies
        .iter()
        .map(|intent| {
            let set = transport(scheme).render(intent);
            set.as_str()
                .split_once(';')
                .map(|(pair, _)| pair.to_owned())
                .expect("a pair")
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The value of the cookie named `name` in `header`.
fn value_of<'a>(header: &'a str, name: &str) -> &'a str {
    header
        .split("; ")
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
        .expect("the cookie")
}

/// A request with `method`, `cookies`, an `Origin` and the CSRF header.
fn request<'a>(
    method: &'a str,
    cookies: &'a [&'a str],
    origin: Option<&'a str>,
    csrf_token: Option<&'a str>,
    authorization: Option<&'a str>,
) -> BrowserRequest<'a> {
    BrowserRequest {
        method,
        cookie_headers: cookies,
        request_origin: &HTTPS_ORIGIN,
        transport: transport(Scheme::Https),
        origin,
        referer: None,
        sec_fetch_site: None,
        csrf_token,
        authorization,
    }
}

/// The session's three cookies, rendered on both transports: `__Host-` and `Secure` over HTTPS,
/// neither over plain HTTP; the access and refresh tokens `HttpOnly`, the CSRF token readable by
/// the page; each living its token's lifetime.
pub(super) async fn the_session_cookies_are_forges_on_both_transports(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let browser = browser_at(&db, T0).await;
    let cookies = browser_session(&db, &browser, &alice, T0).await;
    let refresh = LIFETIMES.refresh.get::<i64>();
    for (scheme, host, secure) in [
        (Scheme::Https, "__Host-", "; Secure"),
        (Scheme::PlainHttp, "", ""),
    ] {
        let rendered: Vec<String> = cookies
            .iter()
            .map(|intent| {
                let set = transport(scheme).render(intent);
                let (pair, attributes) = set.as_str().split_once("; ").expect("attributes");
                let (name, value) = pair.split_once('=').expect("a pair");
                assert!(!value.is_empty(), "{name}");
                format!("{name}; {attributes}")
            })
            .collect();
        assert_eq!(
            rendered,
            [
                format!(
                    "{host}aster-forge-access; Max-Age=60; Path=/; HttpOnly; SameSite=Lax{secure}"
                ),
                format!(
                    "{host}aster-forge-refresh; Max-Age={refresh}; Path=/; HttpOnly; SameSite=Lax{secure}"
                ),
                format!("{host}aster-forge-csrf; Max-Age={refresh}; Path=/; SameSite=Lax{secure}"),
            ]
        );
    }
    assert_eq!(
        csrf_cookie_name(transport(Scheme::Https)),
        "__Host-aster-forge-csrf"
    );
    assert_eq!(
        csrf_cookie_name(transport(Scheme::PlainHttp)),
        "aster-forge-csrf"
    );
    let cleared: Vec<String> = browser
        .cleared()
        .iter()
        .map(|intent| transport(Scheme::Https).render(intent).as_str().to_owned())
        .collect();
    assert!(
        cleared
            .iter()
            .all(|set| set.contains("=; Max-Age=0; Path=/")),
        "{cleared:?}"
    );
    close(database, db).await;
}

/// The credential `request` carries.
async fn auth(browser: &BrowserSessions, request: BrowserRequest<'_>) -> BrowserAuth {
    browser.authenticate(&request).await.expect("authenticate")
}

/// The access cookie authenticates; with an unsafe method only from a trusted source with the
/// double-submit token. `Authorization: Bearer` needs neither, and the cookie wins over it.
pub(super) async fn a_cookie_request_needs_its_source_and_token(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let browser = browser_at(&db, T0).await;
    let cookies = browser_session(&db, &browser, &alice, T0).await;
    let header = cookie_header(Scheme::Https, &cookies);
    let token = value_of(&header, "__Host-aster-forge-csrf");
    let access = value_of(&header, "__Host-aster-forge-access");
    let headers = [header.as_str()];
    assert!(matches!(
        auth(&browser, request("GET", &headers, None, None, None)).await,
        BrowserAuth::Cookie(_)
    ));
    assert!(matches!(
        auth(
            &browser,
            request("POST", &headers, Some(OWN), Some(token), None)
        )
        .await,
        BrowserAuth::Cookie(_)
    ));
    assert!(
        matches!(
            auth(&browser, request("POST", &headers, None, Some(token), None)).await,
            BrowserAuth::Cookie(_)
        ),
        "no source header: the token decides"
    );
    for (origin, csrf, refused) in [
        (Some(OWN), None, BrowserRefusal::CsrfMissing),
        (Some(OWN), Some("forged"), BrowserRefusal::CsrfInvalid),
        (
            Some("https://attacker.example"),
            Some(token),
            BrowserRefusal::UntrustedSource,
        ),
        (
            Some("not an origin"),
            Some(token),
            BrowserRefusal::MalformedSource,
        ),
    ] {
        assert!(
            matches!(
                auth(&browser, request("POST", &headers, origin, csrf, None)).await,
                BrowserAuth::Refused(found) if found == refused
            ),
            "{refused:?}"
        );
    }
    let bearer = format!("Bearer {access}");
    assert!(matches!(
        auth(&browser, request("POST", &[], None, None, Some(&bearer))).await,
        BrowserAuth::Bearer(_)
    ));
    let stale = ["__Host-aster-forge-access=stale"];
    assert!(
        matches!(
            auth(&browser, request("GET", &stale, None, None, Some(&bearer))).await,
            BrowserAuth::Anonymous
        ),
        "the cookie wins, dead or alive"
    );
    let plain = ["aster-forge-access=whatever"];
    assert!(
        matches!(
            auth(&browser, request("GET", &plain, None, None, None)).await,
            BrowserAuth::Anonymous
        ),
        "over HTTPS only the __Host- cookie counts"
    );
    close(database, db).await;
}

/// A refresh reads the refresh cookie only, after the source and token checks: rotated, it sets
/// the three cookies again; without a refresh cookie it clears them; forged, it touches nothing.
pub(super) async fn a_refresh_reads_only_the_cookie(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let browser = browser_at(&db, T0).await;
    let cookies = browser_session(&db, &browser, &alice, T0).await;
    let header = cookie_header(Scheme::Https, &cookies);
    let token = value_of(&header, "__Host-aster-forge-csrf");
    let headers = [header.as_str()];

    let forged = browser
        .refresh(&request("POST", &headers, Some(OWN), None, None), LIFETIMES)
        .await
        .expect("refresh");
    assert!(matches!(
        forged.answer,
        BrowserRefresh::Rejected(BrowserRefusal::CsrfMissing)
    ));
    assert!(
        forged.cookies.is_empty(),
        "a forged request touches no cookie"
    );

    let rotated = browser
        .refresh(
            &request("POST", &headers, Some(OWN), Some(token), None),
            LIFETIMES,
        )
        .await
        .expect("refresh");
    assert!(matches!(rotated.answer, BrowserRefresh::Rotated(_)));
    assert_eq!(rotated.cookies.len(), 3);
    let fresh = cookie_header(Scheme::Https, &rotated.cookies);
    assert_ne!(
        value_of(&fresh, "__Host-aster-forge-csrf"),
        token,
        "a fresh CSRF token with each pair"
    );

    let only_csrf = format!("__Host-aster-forge-csrf={token}");
    let none = browser
        .refresh(
            &request("POST", &[only_csrf.as_str()], Some(OWN), Some(token), None),
            LIFETIMES,
        )
        .await
        .expect("refresh");
    assert!(matches!(
        none.answer,
        BrowserRefresh::Refused(RefreshRefusal::Invalid)
    ));
    assert_eq!(none.cookies, browser.cleared());
    close(database, db).await;
}

/// Sign-out with an expired access token revokes the session its refresh cookie names (#732):
/// its refresh token is refused afterwards, and the cookies are cleared. A forged sign-out revokes
/// nothing; a second one finds nothing live.
pub(super) async fn sign_out_revokes_with_an_expired_access_token(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let browser = browser_at(&db, T0).await;
    let cookies = browser_session(&db, &browser, &alice, T0).await;
    let header = cookie_header(Scheme::Https, &cookies);
    let token = value_of(&header, "__Host-aster-forge-csrf");
    let refresh_token = value_of(&header, "__Host-aster-forge-refresh");
    let headers = [header.as_str()];
    // The access token expired; the refresh token lives.
    let later = browser_at(&db, T0 + 61).await;

    let forged = later
        .sign_out(&request(
            "POST",
            &headers,
            Some("https://attacker.example"),
            Some(token),
            None,
        ))
        .await
        .expect("sign out");
    assert_eq!(
        forged.answer,
        SignOut::Rejected(BrowserRefusal::UntrustedSource)
    );
    assert_eq!(forged.cookies, []);

    let signed_out = later
        .sign_out(&request("POST", &headers, Some(OWN), Some(token), None))
        .await
        .expect("sign out");
    assert_eq!(signed_out.answer, SignOut::Revoked);
    assert_eq!(signed_out.cookies, later.cleared());
    assert!(
        matches!(
            sessions_at(&db, T0 + 61)
                .await
                .refresh(refresh_token, LIFETIMES)
                .await
                .expect("refresh"),
            Refresh::Refused(_)
        ),
        "the session's refresh token is refused"
    );
    let again = later
        .sign_out(&request("POST", &headers, Some(OWN), Some(token), None))
        .await
        .expect("sign out");
    assert_eq!(again.answer, SignOut::NothingLive);
    close(database, db).await;
}
