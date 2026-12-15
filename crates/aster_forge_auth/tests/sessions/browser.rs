//! The browser's session transport (#734): the session's cookies as Forge sets them on both
//! transports, the checks of a cookie-authenticated request, a refresh from the cookie only, and a
//! sign-out that revokes the session from the cookies a browser still holds, its access token
//! expired or not (#732).

use std::sync::LazyLock;

use aster_forge_auth::browser::{
    BrowserAuth, BrowserRefresh, BrowserRefusal, BrowserRequest, BrowserSession, BrowserSessions,
    RequestSourceMode, SignOut, SourceChecked,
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

/// The origin of a request over `scheme`, as the client-address middleware resolves it: to
/// `forge.example.com` over HTTPS, to the LAN origin `192.168.1.10:8080` over plain HTTP.
fn origin_over(scheme: Scheme) -> RequestOrigin {
    TrustedProxies::default().request_origin(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 7)),
        OriginFields {
            scheme: match scheme {
                Scheme::Https => aster_forge_utils::net::Scheme::Https,
                Scheme::PlainHttp => aster_forge_utils::net::Scheme::Http,
            },
            host: Some(match scheme {
                Scheme::Https => "forge.example.com",
                Scheme::PlainHttp => "192.168.1.10:8080",
            }),
            forwarded_proto: None,
            forwarded_host: None,
        },
    )
}

/// The HTTPS request's origin, which every request of these tests comes in on.
static HTTPS_ORIGIN: LazyLock<RequestOrigin> = LazyLock::new(|| origin_over(Scheme::Https));

/// The product's cookie prefix.
fn prefix() -> CookiePrefix {
    CookiePrefix::new("aster-forge").expect("a token")
}

/// The cookie transport of a request over `scheme`.
fn transport(scheme: Scheme) -> CookieTransport {
    CookieTransport::for_request(&origin_over(scheme), &configured(), prefix())
}

/// The product's public origins: its site and a LAN origin.
fn configured() -> PublicSiteOrigins {
    r#"["https://forge.example.com", "http://192.168.1.10:8080"]"#
        .parse()
        .expect("origins")
}

/// The browser transport on the session store at `now`.
async fn browser_at(db: &DatabaseConnection, now: i64) -> BrowserSessions {
    BrowserSessions::new(sessions_at(db, now).await, configured(), prefix())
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
    browser
        .issue(sign_in_source(browser), issued)
        .expect("cookies")
        .cookies
}

/// The source check of a sign-in from the product's own page: the proof `issue` takes.
fn sign_in_source(browser: &BrowserSessions) -> SourceChecked {
    browser
        .check_source(
            &request("POST", &[], Some(OWN), None, None),
            RequestSourceMode::OptionalWhenPresent,
        )
        .expect("the product's own page")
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
    let lan = origin_over(Scheme::PlainHttp);
    let over_lan = BrowserRequest {
        request_origin: &lan,
        ..request("GET", &[], None, None, None)
    };
    assert_eq!(
        browser.csrf_cookie_name(&request("GET", &[], None, None, None)),
        "__Host-aster-forge-csrf"
    );
    assert_eq!(browser.csrf_cookie_name(&over_lan), "aster-forge-csrf");
    assert_eq!(
        browser.transport(&over_lan),
        transport(Scheme::PlainHttp),
        "the transport is the request's own"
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

    for (origin, csrf, refused) in [
        (Some(OWN), None, BrowserRefusal::CsrfMissing),
        // Another site's page, the double-submit token in hand: the source check refuses it,
        // so the refresh makes no proof and sets no cookie (#829).
        (
            Some("https://attacker.example"),
            Some(token),
            BrowserRefusal::UntrustedSource,
        ),
    ] {
        let forged = browser
            .refresh(&request("POST", &headers, origin, csrf, None), LIFETIMES)
            .await
            .expect("refresh");
        assert!(
            matches!(forged.answer, BrowserRefresh::Rejected(why) if why == refused),
            "{:?}",
            forged.answer
        );
        assert!(
            forged.cookies.is_empty(),
            "a forged request touches no cookie"
        );
    }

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

/// A browser sign-in and refresh hand the product the session's account and restriction (#821),
/// the restriction being the one its access token carries, for each restriction: none, a password
/// change due (both from the sign-in), and the access review a reset made due (set on the session
/// row only: this store test has no flows; `tests/flows/access_review.rs` issues one by a reset).
/// A refresh answers them on a rotation and within the grace window alike, from the session row,
/// never from the account: henry's account gets a password change due after the sign-in and his
/// session stays unrestricted, julia's account has no review due and her session stays reviewed.
pub(super) async fn the_browser_answers_carry_the_account_and_restriction(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let browser = browser_at(&db, T0).await;
    for (username, restriction) in [
        ("henry", Restriction::None),
        ("irene", Restriction::MustChangePassword),
        ("julia", Restriction::ReviewAccess),
    ] {
        let account = create_with(&db, &store, username, &format!("{username}@example.com"))
            .await
            .account();
        let change_due = format!(
            "UPDATE {TABLE} SET must_change_password = TRUE WHERE id = {}",
            account.id().get()
        );
        if restriction == Restriction::MustChangePassword {
            execute(&db, &change_due).await;
        }
        let issued = issued_session(&db, &account, T0).await;
        if restriction == Restriction::ReviewAccess {
            // Only a reset's sign-in opens a reviewed session (the flows' test issues one): this
            // passkey sign-in issued an unrestricted one, so its answer is not julia's case; the
            // review goes on the session row, and the refreshes answer it below.
            execute(
                &db,
                &format!(
                    "UPDATE aster_forge_auth_sessions SET restriction = 'review_access', \
                     opened_by_reset = TRUE WHERE id = '{}'",
                    issued.session().as_str()
                ),
            )
            .await;
        } else {
            assert_eq!(issued.account(), account.id(), "{username}");
            assert_eq!(issued.username(), username);
            assert_eq!(issued.restriction(), restriction, "{username}");
        }
        if restriction == Restriction::None {
            // The account changes after the sign-in; the session keeps its own restriction.
            execute(&db, &change_due).await;
        }
        let signed_in = browser
            .issue(sign_in_source(&browser), issued)
            .expect("cookies");
        if restriction != Restriction::ReviewAccess {
            carries(
                &db,
                &signed_in.answer,
                &signed_in.cookies,
                &account,
                restriction,
            )
            .await;
        }
        // A rotation, then the same cookies again within the grace window.
        let header = cookie_header(Scheme::Https, &signed_in.cookies);
        let token = value_of(&header, "__Host-aster-forge-csrf");
        for refresh in ["rotation", "grace"] {
            let refreshed = browser
                .refresh(
                    &request("POST", &[header.as_str()], Some(OWN), Some(token), None),
                    LIFETIMES,
                )
                .await
                .expect("refresh");
            let BrowserRefresh::Rotated(session) = &refreshed.answer else {
                panic!("{username} {refresh}: {:?}", refreshed.answer);
            };
            carries(&db, session, &refreshed.cookies, &account, restriction).await;
        }
    }
    close(database, db).await;
}

/// `session` (a browser sign-in's or rotation's answer) names `account` and `restriction`, and
/// the live session of its access cookie (in `cookies`) reads the same: the answer is the
/// token's, no second rule.
async fn carries(
    db: &DatabaseConnection,
    session: &BrowserSession,
    cookies: &[CookieIntent],
    account: &Account,
    restriction: Restriction,
) {
    assert_eq!(session.account(), account.id());
    assert_eq!(session.username(), account.username());
    assert_eq!(session.restriction(), restriction);
    let header = cookie_header(Scheme::Https, cookies);
    let live = sessions_at(db, T0)
        .await
        .live(value_of(&header, "__Host-aster-forge-access"))
        .await
        .expect("live read")
        .expect("live");
    assert_eq!(live.session(), session.session());
    assert_eq!(live.account().id(), account.id());
    assert_eq!(live.restriction(), restriction);
}

/// The source check that makes the proof `issue` takes (#829): in both modes a request from
/// another site (its `Origin`, or a cross-site `Sec-Fetch-Site`) is refused with no proof, and
/// the product's own page passes; a request that names no source passes where none is required
/// (it is not a browser's) and is refused where one is. That `issue` needs the proof is the
/// compiler's (the `compile_fail` doctests on `SourceChecked`).
pub(super) async fn the_cookies_need_a_checked_source(backend: Backend) {
    let (database, db, _store, _clock) = open(backend).await;
    let browser = browser_at(&db, T0).await;
    let check = |origin: Option<&str>, mode| {
        browser.check_source(&request("POST", &[], origin, None, None), mode)
    };
    for mode in [
        RequestSourceMode::OptionalWhenPresent,
        RequestSourceMode::Required,
    ] {
        assert_eq!(
            check(Some("https://attacker.example"), mode).err(),
            Some(BrowserRefusal::UntrustedSource),
            "{mode:?}"
        );
        assert!(check(Some(OWN), mode).is_ok(), "{mode:?}");
        // Sec-Fetch-Site of another site, which a browser sets on every request.
        let cross_site = BrowserRequest {
            sec_fetch_site: Some("cross-site"),
            ..request("POST", &[], None, None, None)
        };
        assert_eq!(
            browser.check_source(&cross_site, mode).err(),
            Some(BrowserRefusal::UntrustedSource),
            "{mode:?}"
        );
    }
    assert!(
        check(None, RequestSourceMode::OptionalWhenPresent).is_ok(),
        "no source named: not a browser's request"
    );
    assert_eq!(
        check(None, RequestSourceMode::Required).err(),
        Some(BrowserRefusal::UntrustedSource),
        "a page's external step names its source"
    );
    close(database, db).await;
}

/// `header` without the cookie named `name`: what a browser sends once that cookie expired.
fn header_without(header: &str, name: &str) -> String {
    header
        .split("; ")
        .filter(|pair| pair.split_once('=').map(|(found, _)| found) != Some(name))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Whether the session the refresh token `refresh_token` names is still refreshable at `now`.
async fn refreshable(db: &DatabaseConnection, refresh_token: &str, now: i64) -> bool {
    matches!(
        sessions_at(db, now)
            .await
            .refresh(refresh_token, LIFETIMES)
            .await
            .expect("refresh"),
        Refresh::Rotated(_)
    )
}

/// How many sessions are revoked.
async fn revoked(db: &DatabaseConnection) -> i64 {
    scalar::<i64>(
        db,
        &format!(
            "SELECT COUNT(*) FROM {} WHERE revoked_at IS NOT NULL",
            aster_forge_auth::SESSIONS_TABLE
        ),
    )
    .await
    .expect("a count")
}

/// `answer` revoked a session of `account`, and names it (#821: the product's sign-out audit).
fn revoked_for(answer: &SignOut, account: &Account) {
    let SignOut::Revoked {
        account: revoked,
        username,
    } = answer
    else {
        panic!("revoked: {answer:?}");
    };
    assert_eq!(*revoked, account.id());
    assert_eq!(username, account.username());
}

/// Sign-out once the access token expired revokes the session the refresh cookie names (#732),
/// and answers its account.
/// The browser dropped the access cookie with its `Max-Age`, so the request carries the refresh
/// and CSRF cookies only, and still passes the source and double-submit checks first: a forged one
/// revokes nothing and touches no cookie. Signed out, the cookies are cleared and the refresh
/// token is refused; a second sign-out finds nothing live.
pub(super) async fn sign_out_revokes_with_an_expired_access_token(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let browser = browser_at(&db, T0).await;
    let cookies = browser_session(&db, &browser, &alice, T0).await;
    let full = cookie_header(Scheme::Https, &cookies);
    let token = value_of(&full, "__Host-aster-forge-csrf");
    let refresh_token = value_of(&full, "__Host-aster-forge-refresh");
    let header = header_without(&full, "__Host-aster-forge-access");
    let headers = [header.as_str()];
    // The access token expired (and its cookie with it); the refresh token lives.
    let later = browser_at(&db, T0 + 61).await;

    for (origin, csrf, refused) in [
        (
            Some("https://attacker.example"),
            Some(token),
            BrowserRefusal::UntrustedSource,
        ),
        (Some(OWN), None, BrowserRefusal::CsrfMissing),
    ] {
        let forged = later
            .sign_out(&request("POST", &headers, origin, csrf, None))
            .await
            .expect("sign out");
        assert_eq!(forged.answer, SignOut::Rejected(refused));
        assert_eq!(forged.cookies, []);
    }
    assert_eq!(revoked(&db).await, 0, "a forged sign-out revoked nothing");

    let signed_out = later
        .sign_out(&request("POST", &headers, Some(OWN), Some(token), None))
        .await
        .expect("sign out");
    revoked_for(&signed_out.answer, &alice);
    assert_eq!(signed_out.cookies, later.cleared());
    assert!(
        !refreshable(&db, refresh_token, T0 + 61).await,
        "the session's refresh token is refused"
    );
    let again = later
        .sign_out(&request("POST", &headers, Some(OWN), Some(token), None))
        .await
        .expect("sign out");
    assert_eq!(again.answer, SignOut::NothingLive);
    assert_eq!(again.cookies, later.cleared());
    close(database, db).await;
}

/// While the access token lives, sign-out revokes the session it names, from the access and CSRF
/// cookies alone, and answers its account.
pub(super) async fn sign_out_revokes_the_live_access_cookies_session(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let browser = browser_at(&db, T0).await;
    let cookies = browser_session(&db, &browser, &alice, T0).await;
    let full = cookie_header(Scheme::Https, &cookies);
    let token = value_of(&full, "__Host-aster-forge-csrf");
    let refresh_token = value_of(&full, "__Host-aster-forge-refresh");
    let header = header_without(&full, "__Host-aster-forge-refresh");
    let headers = [header.as_str()];
    let signed_out = browser
        .sign_out(&request("POST", &headers, Some(OWN), Some(token), None))
        .await
        .expect("sign out");
    revoked_for(&signed_out.answer, &alice);
    assert_eq!(signed_out.cookies, browser.cleared());
    assert!(
        !refreshable(&db, refresh_token, T0).await,
        "the session the access token named is revoked"
    );
    close(database, db).await;
}

/// A token whose subject is not the account of the session it names revokes nothing: the session
/// row is moved to bob, so alice's token names bob's session, and bob's lock acts on nothing. A
/// failed revoke (a trigger refuses the session row's update, after the reads and both locks)
/// answers the error with no cookie to clear: the browser keeps its cookies and signs out again.
pub(super) async fn a_sign_out_needs_the_sessions_own_subject_and_a_database(backend: Backend) {
    let (database, db, store, _clock) = open(backend).await;
    let alice = alice(&db, &store).await;
    let bob = create_with(&db, &store, "bobby", "bob@example.com")
        .await
        .account();
    let browser = browser_at(&db, T0).await;
    let cookies = browser_session(&db, &browser, &alice, T0).await;
    let header = cookie_header(Scheme::Https, &cookies);
    let token = value_of(&header, "__Host-aster-forge-csrf");
    let headers = [header.as_str()];
    let table = aster_forge_auth::SESSIONS_TABLE;
    execute(
        &db,
        &format!(
            "UPDATE {table} SET account_id = {} WHERE account_id = {}",
            bob.id(),
            alice.id()
        ),
    )
    .await;
    let signed_out = browser
        .sign_out(&request("POST", &headers, Some(OWN), Some(token), None))
        .await
        .expect("sign out");
    assert_eq!(signed_out.answer, SignOut::NothingLive);
    assert_eq!(revoked(&db).await, 0, "no session was revoked");

    let cookies = browser_session(&db, &browser, &alice, T0).await;
    let header = cookie_header(Scheme::Https, &cookies);
    let token = value_of(&header, "__Host-aster-forge-csrf");
    let headers = [header.as_str()];
    refuse_session_updates(&db).await;
    assert!(matches!(
        browser
            .sign_out(&request("POST", &headers, Some(OWN), Some(token), None))
            .await,
        Err(AccountStoreError::Database(_))
    ));
    assert_eq!(revoked(&db).await, 0, "the refused revoke wrote nothing");
    close(database, db).await;
}

/// A trigger that refuses every update of a session row, so a write fails after its reads.
async fn refuse_session_updates(db: &DatabaseConnection) {
    let table = aster_forge_auth::SESSIONS_TABLE;
    match db.get_database_backend() {
        DatabaseBackend::Sqlite => {
            execute(
                db,
                &format!(
                    "CREATE TRIGGER refuse_session_updates BEFORE UPDATE ON {table} \
                     BEGIN SELECT RAISE(ABORT, 'injected fault'); END"
                ),
            )
            .await;
        }
        DatabaseBackend::Postgres => {
            execute(
                db,
                "CREATE FUNCTION refuse_session_updates() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN RAISE EXCEPTION 'injected fault'; END $$",
            )
            .await;
            execute(
                db,
                &format!(
                    "CREATE TRIGGER refuse_session_updates BEFORE UPDATE ON {table} \
                     FOR EACH ROW EXECUTE FUNCTION refuse_session_updates()"
                ),
            )
            .await;
        }
        DatabaseBackend::MySql => {
            // `CREATE TRIGGER` is outside `MySQL`'s prepared-statement protocol.
            aster_forge_db::ExecuteSql::execute_unprepared_sql(
                db,
                &format!(
                    "CREATE TRIGGER refuse_session_updates BEFORE UPDATE ON {table} FOR EACH ROW \
                     SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'injected fault'"
                ),
                None,
            )
            .await
            .expect("trigger");
        }
        other => panic!("no fault injection for {other:?}"),
    }
}
