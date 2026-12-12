//! The browser's session transport (#734): the session's cookies as Forge sets them on both
//! transports, the checks of a cookie-authenticated request, a refresh from the cookie only, and a
//! sign-out that revokes the session with an expired access token (#732).

use aster_forge_auth::browser::{
    BrowserAuth, BrowserRefresh, BrowserRefusal, BrowserRequest, BrowserSessionPolicy,
    BrowserSessions, OwnOrigin, SignOut,
};
use aster_forge_auth::cookies::{CookieIntent, CookieTransport};
use aster_forge_auth::sessions::{Refresh, RefreshRefusal};

use super::*;

/// The product's own origin.
const OWN: &str = "https://forge.example.com";

/// How the tests' browsers reach the product.
#[derive(Clone, Copy, Debug)]
enum Scheme {
    Https,
    PlainHttp,
}

/// The transport of a product whose one public origin is reached over `scheme`.
fn transport(scheme: Scheme) -> CookieTransport {
    let origins = match scheme {
        Scheme::Https => r#"["https://forge.example.com"]"#,
        Scheme::PlainHttp => r#"["http://forge.example.com"]"#,
    }
    .parse()
    .expect("origins");
    CookieTransport::new(&origins, "aster-forge").expect("a token")
}

/// The browser transport over `scheme`, on the session store at `now`.
async fn browser_at(db: &DatabaseConnection, now: i64, scheme: Scheme) -> BrowserSessions {
    BrowserSessions::new(
        sessions_at(db, now).await,
        BrowserSessionPolicy {
            transport: transport(scheme),
            own_origin: OwnOrigin::Configured {
                scheme: "https".to_owned(),
                host: "forge.example.com".to_owned(),
            },
            trusted_origins: Vec::new(),
        },
    )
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
        host: Some("forge.example.com"),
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
    let browser = browser_at(&db, T0, Scheme::Https).await;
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
    assert_eq!(browser.csrf_cookie_name(), "__Host-aster-forge-csrf");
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

/// The access cookie authenticates; with an unsafe method only from a trusted source with the
/// double-submit token. `Authorization: Bearer` needs neither, and the cookie wins over it.
pub(super) async fn a_cookie_request_needs_its_source_and_token(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let browser = browser_at(&db, T0, Scheme::Https).await;
    let cookies = browser_session(&db, &browser, &alice, T0).await;
    let header = cookie_header(Scheme::Https, &cookies);
    let token = value_of(&header, "__Host-aster-forge-csrf");
    let access = value_of(&header, "__Host-aster-forge-access");
    let headers = [header.as_str()];
    let auth = |request: BrowserRequest<'_>| {
        let browser = browser.clone();
        async move { browser.authenticate(&request).await.expect("authenticate") }
    };
    assert!(matches!(
        auth(request("GET", &headers, None, None, None)).await,
        BrowserAuth::Cookie(_)
    ));
    assert!(matches!(
        auth(request("POST", &headers, Some(OWN), Some(token), None)).await,
        BrowserAuth::Cookie(_)
    ));
    assert!(
        matches!(
            auth(request("POST", &headers, None, Some(token), None)).await,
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
                auth(request("POST", &headers, origin, csrf, None)).await,
                BrowserAuth::Refused(found) if found == refused
            ),
            "{refused:?}"
        );
    }
    let bearer = format!("Bearer {access}");
    assert!(matches!(
        auth(request("POST", &[], None, None, Some(&bearer))).await,
        BrowserAuth::Bearer(_)
    ));
    let stale = ["__Host-aster-forge-access=stale"];
    assert!(
        matches!(
            auth(request("GET", &stale, None, None, Some(&bearer))).await,
            BrowserAuth::Anonymous
        ),
        "the cookie wins, dead or alive"
    );
    let plain = ["aster-forge-access=whatever"];
    assert!(
        matches!(
            auth(request("GET", &plain, None, None, None)).await,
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
    let browser = browser_at(&db, T0, Scheme::Https).await;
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
    let browser = browser_at(&db, T0, Scheme::Https).await;
    let cookies = browser_session(&db, &browser, &alice, T0).await;
    let header = cookie_header(Scheme::Https, &cookies);
    let token = value_of(&header, "__Host-aster-forge-csrf");
    let refresh_token = value_of(&header, "__Host-aster-forge-refresh");
    let headers = [header.as_str()];
    // The access token expired; the refresh token lives.
    let later = browser_at(&db, T0 + 61, Scheme::Https).await;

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
    assert!(forged.cookies.is_empty());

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
