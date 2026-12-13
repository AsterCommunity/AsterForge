//! Signed-wire, resource, namespace, time and redaction contracts; no wall-clock sleeps.

#![expect(
    clippy::indexing_slicing,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]
use crate::shared::*;
use crate::tokens::*;
use aster_forge_crypto::{HmacAlgorithm, hmac_sign};
use aster_forge_utils::time::ManualClock;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::mem::{Discriminant, discriminant};
use std::sync::Arc;

/// `result` with its error reduced to its variant: `AuthError` has no `PartialEq` (`Encoding`
/// carries its cause), and these checks compare the variant.
fn by_variant<T>(
    result: std::result::Result<T, AuthError>,
) -> std::result::Result<T, Discriminant<AuthError>> {
    result.map_err(|error| discriminant(&error))
}

/// A signer whose pairs are issued at `at` (Unix seconds): the clock the session store's row
/// gives in production.
struct Clocked {
    signer: JwtSigner,
    at: i64,
}

fn clocked(key: JwtKey, domain: JwtDomain, at: i64, ids: Arc<dyn IdSource>) -> Clocked {
    Clocked {
        signer: JwtSigner::with_ids(key, domain, ids),
        at,
    }
}

impl Clocked {
    /// The pair of one session, issued at `self.at`.
    fn issue(
        &self,
        subject: AccountPublicId,
        session: SessionId,
        version: SessionVersion,
        restriction: Restriction,
        lifetimes: TokenLifetimes,
    ) -> Result<AuthTokenPair> {
        let expiry = |lifetime: TokenLifetime| self.at.saturating_add(lifetime.get::<i64>());
        self.signer.sign_pair(&super::PairClaims {
            subject,
            session,
            version,
            restriction,
            refresh_jti: self.signer.next_refresh_jti()?,
            issued_at: self.at,
            access_expires_at: expiry(lifetimes.access),
            refresh_expires_at: expiry(lifetimes.refresh),
        })
    }
}

const NOW: i64 = 1_700_000_000;

/// A clock fixed at `seconds` since the Unix epoch.
fn fixed(seconds: i64) -> ManualClock {
    ManualClock::new(chrono::DateTime::from_timestamp(seconds, 0).expect("in range"))
}
const KEY: &[u8] = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
struct TestIds;
impl IdSource for TestIds {
    fn next_id(&self) -> Result<RefreshJti> {
        RefreshJti::new("refresh-jti-secret")
    }
}
fn domain() -> JwtDomain {
    JwtDomain::new("issuer", "local-web").unwrap()
}
const LIFETIMES: TokenLifetimes = TokenLifetimes {
    access: TokenLifetime::secs::<60>(),
    refresh: TokenLifetime::secs::<600>(),
};
fn signer(at: i64) -> Clocked {
    clocked(JwtKey::hmac(KEY).unwrap(), domain(), at, Arc::new(TestIds))
}
fn verifier(at: i64) -> JwtVerifier {
    JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        domain(),
        JwtLeeway::secs::<0>(),
        Arc::new(fixed(at)),
    )
}
fn pair() -> AuthTokenPair {
    signer(NOW)
        .issue(
            "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
                .parse::<AccountPublicId>()
                .unwrap(),
            SessionId::new("session-1").unwrap(),
            SessionVersion::new(7),
            Restriction::None,
            LIFETIMES,
        )
        .unwrap()
}
fn claims() -> Value {
    json!({"sub":"dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741","sid":"session-1","session_version":7,"token_type":"refresh","jti":"refresh-jti-secret","restriction":"none","iat":NOW,"exp":NOW+600,"iss":"issuer","aud":"local-web"})
}
fn sign_input(input: &str, algorithm: JwtAlgorithm) -> String {
    let hmac = match algorithm {
        JwtAlgorithm::Hs256 => HmacAlgorithm::Sha256,
        JwtAlgorithm::Hs384 => HmacAlgorithm::Sha384,
        JwtAlgorithm::Hs512 => HmacAlgorithm::Sha512,
    };
    let tag = URL_SAFE_NO_PAD.encode(hmac_sign(hmac, KEY, input.as_bytes()).unwrap().as_bytes());
    format!("{input}.{tag}")
}

fn signed(value: &Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"HS256"}"#);
    let payload = URL_SAFE_NO_PAD.encode(value.to_string());
    sign_input(&format!("{header}.{payload}"), JwtAlgorithm::Hs256)
}
fn verify(value: &Value) -> Result<VerifiedToken> {
    verifier(NOW).verify(&signed(value), AuthTokenType::Refresh)
}

#[test]
fn pairs_bind_the_public_id_to_one_session_and_distinct_purposes() {
    for subject in [
        "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
            .parse::<AccountPublicId>()
            .unwrap(),
        AccountPublicId::generate(),
    ] {
        for restriction in [Restriction::None, Restriction::MustChangePassword] {
            let pair = signer(NOW)
                .issue(
                    subject,
                    SessionId::new("session-1").unwrap(),
                    SessionVersion::new(7),
                    restriction,
                    LIFETIMES,
                )
                .unwrap();
            let access = verifier(NOW)
                .verify(&pair.access_token, AuthTokenType::Access)
                .unwrap()
                .into_claims();
            let refresh = verifier(NOW)
                .verify(&pair.refresh_token, AuthTokenType::Refresh)
                .unwrap()
                .into_claims();
            assert_eq!(access.sub, subject);
            assert_eq!(refresh.sub, subject);
            assert_eq!(access.sid, refresh.sid);
            assert_eq!(access.session_version.value(), 7);
            assert_eq!(access.restriction, restriction);
            assert_eq!(access.exp - access.iat, 60);
            assert_eq!(refresh.exp - refresh.iat, 600);
            assert!(access.jti.is_none());
            assert_eq!(refresh.jti, Some(pair.refresh_jti));
            assert!(matches!(
                verifier(NOW).verify(&pair.access_token, AuthTokenType::Refresh),
                Err(AuthError::WrongTokenType)
            ));
            assert!(matches!(
                verifier(NOW).verify(&pair.refresh_token, AuthTokenType::Access),
                Err(AuthError::WrongTokenType)
            ));
        }
    }
}

#[test]
fn all_required_claims_are_rejected_when_absent() {
    for field in [
        "sub",
        "sid",
        "session_version",
        "token_type",
        "jti",
        "restriction",
        "iat",
        "exp",
        "iss",
        "aud",
    ] {
        let mut value = claims();
        value.as_object_mut().unwrap().remove(field);
        assert!(verify(&value).is_err(), "missing {field}");
    }
}

#[test]
fn signed_invalid_identifiers_cannot_bypass_newtype_constructors() {
    for field in ["sub", "sid", "jti"] {
        for bad in [
            String::new(),
            " ".into(),
            "line\nbreak".into(),
            "x".repeat(257),
        ] {
            let mut value = claims();
            value[field] = json!(bad);
            assert!(verify(&value).is_err(), "invalid {field}");
        }
    }
    assert!(SessionId::new("valid/session").is_ok());
}

/// The subject is only ever a canonical UUID v4 public id (#227): a token signed with the right
/// key whose `sub` is the internal integer id (every token issued before the change), or any other
/// form of a UUID, fails verification, so the user signs in again.
#[test]
fn a_subject_other_than_a_canonical_v4_public_id_is_rejected() {
    for bad in [
        json!(42),
        json!("42"),
        json!("DBF9A5AC-A36A-4BFB-8D65-4E9A8954B741"),
        json!("dbf9a5aca36a4bfb8d654e9a8954b741"),
        json!("{dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741}"),
        json!("urn:uuid:dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"),
        json!(" dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"),
        // Version 1 and version 7 UUIDs: canonical, but not random.
        json!("dbf9a5ac-a36a-1bfb-8d65-4e9a8954b741"),
        json!("0190f1e2-a36a-7bfb-8d65-4e9a8954b741"),
        // Version 4, but not the RFC 9562 variant.
        json!("dbf9a5ac-a36a-4bfb-0d65-4e9a8954b741"),
        json!("00000000-0000-0000-0000-000000000000"),
    ] {
        let mut value = claims();
        value["sub"] = bad.clone();
        assert!(
            matches!(verify(&value), Err(AuthError::InvalidToken)),
            "{bad}"
        );
    }
    let canonical = verify(&claims()).unwrap().into_claims().sub;
    assert_eq!(
        canonical.to_string(),
        "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
    );
}

#[test]
fn public_ids_parse_only_their_canonical_v4_form() {
    let id = AccountPublicId::generate();
    assert_eq!(id.to_string().parse::<AccountPublicId>(), Ok(id));
    assert_eq!(AccountPublicId::try_from(id.get()), Ok(id));
    assert_ne!(AccountPublicId::generate(), id);
    for (text, error) in [
        ("42", AccountPublicIdError::NotCanonical),
        ("", AccountPublicIdError::NotCanonical),
        (
            "DBF9A5AC-A36A-4BFB-8D65-4E9A8954B741",
            AccountPublicIdError::NotCanonical,
        ),
        (
            "dbf9a5aca36a4bfb8d654e9a8954b741",
            AccountPublicIdError::NotCanonical,
        ),
        (
            "dbf9a5ac-a36a-1bfb-8d65-4e9a8954b741",
            AccountPublicIdError::NotVersion4,
        ),
        (
            "dbf9a5ac-a36a-4bfb-cd65-4e9a8954b741",
            AccountPublicIdError::NotVersion4,
        ),
    ] {
        assert_eq!(text.parse::<AccountPublicId>(), Err(error), "{text}");
    }
    assert_eq!(
        AccountPublicId::try_from(uuid::Uuid::nil()),
        Err(AccountPublicIdError::NotVersion4)
    );
}

#[test]
fn strict_namespace_and_claim_types_prevent_cross_product_or_cross_protocol_use() {
    for (field, bad, error) in [
        ("iss", json!("other"), AuthError::IssuerMismatch),
        ("aud", json!("oauth-api"), AuthError::AudienceMismatch),
        ("aud", json!(["local-web"]), AuthError::InvalidToken),
        ("token_type", json!("id_token"), AuthError::InvalidToken),
        (
            "restriction",
            json!("administrator"),
            AuthError::InvalidToken,
        ),
        ("session_version", json!(-1), AuthError::InvalidToken),
        ("session_version", json!("7"), AuthError::InvalidToken),
        ("iat", json!(u64::MAX), AuthError::InvalidToken),
        ("exp", json!("tomorrow"), AuthError::InvalidToken),
    ] {
        let mut value = claims();
        value[field] = bad;
        assert_eq!(
            by_variant(verify(&value)),
            Err(discriminant(&error)),
            "{field}"
        );
    }
    let old = json!({"sub":"42","user_id":42,"session_version":7,"token_type":"refresh","password_change":false,"jti":"old","exp":NOW+600});
    assert!(verify(&old).is_err());
}

#[test]
fn key_and_algorithm_are_checked_even_for_validly_signed_tokens() {
    let token = signed(&claims());
    let wrong = JwtVerifier::new(
        JwtKey::hmac([b'z'; 64]).unwrap(),
        domain(),
        JwtLeeway::secs::<0>(),
        Arc::new(fixed(NOW)),
    );
    assert!(matches!(
        wrong.verify(&token, AuthTokenType::Refresh),
        Err(AuthError::InvalidToken)
    ));
    for (algorithm, name) in [
        (JwtAlgorithm::Hs256, "HS256"),
        (JwtAlgorithm::Hs384, "HS384"),
        (JwtAlgorithm::Hs512, "HS512"),
    ] {
        let header = URL_SAFE_NO_PAD.encode(json!({"typ": "JWT", "alg": name}).to_string());
        let payload = URL_SAFE_NO_PAD.encode(claims().to_string());
        let token = sign_input(&format!("{header}.{payload}"), algorithm);
        let validator = JwtVerifier::new(
            JwtKey::hmac(KEY).unwrap(),
            domain().with_algorithm(algorithm),
            JwtLeeway::secs::<0>(),
            Arc::new(fixed(NOW)),
        );
        assert!(validator.verify(&token, AuthTokenType::Refresh).is_ok());
        if algorithm != JwtAlgorithm::Hs256 {
            assert!(matches!(
                verifier(NOW).verify(&token, AuthTokenType::Refresh),
                Err(AuthError::AlgorithmMismatch)
            ));
        }
    }
    let mut changed = token.into_bytes();
    let last = changed.len() - 2;
    changed[last] = if changed[last] == b'a' { b'b' } else { b'a' };
    assert!(
        verifier(NOW)
            .verify(
                std::str::from_utf8(&changed).unwrap(),
                AuthTokenType::Refresh
            )
            .is_err()
    );
}

#[test]
fn exclusive_expiry_inclusive_not_before_and_future_issuance_boundaries() {
    let pair = pair();
    assert!(
        verifier(NOW + 59)
            .verify(&pair.access_token, AuthTokenType::Access)
            .is_ok()
    );
    assert!(matches!(
        verifier(NOW + 60).verify(&pair.access_token, AuthTokenType::Access),
        Err(AuthError::Expired)
    ));
    let skew = JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        domain(),
        JwtLeeway::secs::<5>(),
        Arc::new(fixed(NOW + 64)),
    );
    assert!(
        skew.verify(&pair.access_token, AuthTokenType::Access)
            .is_ok()
    );
    let skew_end = JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        domain(),
        JwtLeeway::secs::<5>(),
        Arc::new(fixed(NOW + 65)),
    );
    assert!(matches!(
        skew_end.verify(&pair.access_token, AuthTokenType::Access),
        Err(AuthError::Expired)
    ));
    let mut value = claims();
    value["nbf"] = json!(NOW + 1);
    assert!(matches!(verify(&value), Err(AuthError::NotYetValid)));
    assert!(
        verifier(NOW + 1)
            .verify(&signed(&value), AuthTokenType::Refresh)
            .is_ok()
    );
    value = claims();
    value["iat"] = json!(NOW + 1);
    assert!(matches!(verify(&value), Err(AuthError::NotYetValid)));
}

#[test]
fn negative_inconsistent_and_overflowing_times_fail_without_panics() {
    for (field, bad) in [
        ("iat", -1),
        ("exp", NOW),
        ("exp", -1),
        ("nbf", -1),
        ("nbf", NOW + 600),
    ] {
        let mut value = claims();
        value[field] = json!(bad);
        assert!(matches!(verify(&value), Err(AuthError::InvalidToken)));
    }
    // The latest time a session row can hold still issues: whole seconds of chrono's range are
    // far inside `i64`, so `now + ttl` cannot overflow.
    let latest = chrono::DateTime::<chrono::Utc>::MAX_UTC;
    let issued = clocked(
        JwtKey::hmac(KEY).unwrap(),
        domain(),
        latest.timestamp(),
        Arc::new(TestIds),
    )
    .issue(
        "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
            .parse::<AccountPublicId>()
            .unwrap(),
        SessionId::new("s").unwrap(),
        SessionVersion::new(1),
        Restriction::None,
        LIFETIMES,
    )
    .unwrap();
    assert_eq!(issued.refresh_expires_at, latest.timestamp() + 600);
    let mut value = claims();
    // The latest clock reading there is, and an expiry at `i64::MAX`: `exp + leeway` must not wrap.
    let latest = chrono::DateTime::<chrono::Utc>::MAX_UTC;
    value["iat"] = json!(latest.timestamp() - 100);
    value["exp"] = json!(i64::MAX);
    let edge = JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        domain(),
        JwtLeeway::secs::<10>(),
        Arc::new(ManualClock::new(latest)),
    );
    assert!(edge.verify(&signed(&value), AuthTokenType::Refresh).is_ok());
}

#[test]
fn malformed_and_oversized_tokens_fail_before_unbounded_parsing() {
    for token in [
        "",
        ".",
        "a.b.c",
        "a.b.c.d",
        "eyJhbGciOiJub25lIn0.e30.",
        "💥",
    ] {
        assert!(verifier(NOW).verify(token, AuthTokenType::Access).is_err());
    }
    assert!(matches!(
        verifier(NOW).verify(&"x".repeat(16385), AuthTokenType::Access),
        Err(AuthError::TokenTooLarge)
    ));
    let token = signed(&long_claims());
    for (limit, expected) in [
        (token.len() - 1, Err(AuthError::TokenTooLarge)),
        (token.len(), Ok(())),
        (token.len() + 1, Ok(())),
    ] {
        assert_eq!(
            by_variant(
                verifier_with_budget(limit)
                    .verify(&token, AuthTokenType::Refresh)
                    .map(drop)
            ),
            by_variant(expected),
            "{limit}"
        );
    }
}

/// Claims whose signed token is a little over 1 KiB, the smallest size budget.
fn long_claims() -> Value {
    let mut value = claims();
    value["sid"] = json!("s".repeat(256));
    value["jti"] = json!("j".repeat(256));
    value["session_version"] = json!(u64::MAX);
    value
}

fn verifier_with_budget(bytes: usize) -> JwtVerifier {
    let budget = TokenBytes::try_from(u64::try_from(bytes).unwrap()).unwrap();
    JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        domain().with_max_token_bytes(budget),
        JwtLeeway::secs::<0>(),
        Arc::new(fixed(NOW)),
    )
}

/// The size budget applies to both tokens of an issued pair; a pair at the budget is issued.
#[test]
fn a_pair_over_the_size_budget_is_not_issued() {
    let long = JwtDomain::new("i".repeat(256), "a".repeat(256)).unwrap();
    let issue = |domain: JwtDomain| {
        clocked(JwtKey::hmac(KEY).unwrap(), domain, NOW, Arc::new(TestIds)).issue(
            "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
                .parse::<AccountPublicId>()
                .unwrap(),
            SessionId::new("s".repeat(256)).unwrap(),
            SessionVersion::new(7),
            Restriction::None,
            LIFETIMES,
        )
    };
    let pair = issue(long.clone()).unwrap();
    // The refresh token is the longer one: it carries the refresh identity.
    assert!(pair.refresh_token.len() > pair.access_token.len());
    let budget = |bytes: usize| TokenBytes::try_from(u64::try_from(bytes).unwrap()).unwrap();
    let exact = budget(pair.refresh_token.len());
    assert_eq!(
        by_variant(issue(long.clone().with_max_token_bytes(exact))),
        Ok(pair.clone())
    );
    let one_less = budget(pair.refresh_token.len() - 1);
    assert!(matches!(
        issue(long.with_max_token_bytes(one_less)),
        Err(AuthError::TokenTooLarge)
    ));
}

/// Each issuance takes its own lifetimes: one signer serves live configuration.
#[test]
fn lifetimes_are_chosen_per_issuance() {
    let signer = signer(NOW);
    for (access, refresh) in [(1, 31_536_000), (900, 604_800), (31_536_000, 1)] {
        let lifetime = |secs: u32| TokenLifetime::try_from(u64::from(secs)).unwrap();
        let pair = signer
            .issue(
                "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
                    .parse::<AccountPublicId>()
                    .unwrap(),
                SessionId::new("s").unwrap(),
                SessionVersion::new(1),
                Restriction::None,
                TokenLifetimes {
                    access: lifetime(access),
                    refresh: lifetime(refresh),
                },
            )
            .unwrap();
        assert_eq!(pair.access_expires_at, NOW + i64::from(access));
        assert_eq!(pair.refresh_expires_at, NOW + i64::from(refresh));
        for (token, kind, secs) in [
            (&pair.access_token, AuthTokenType::Access, access),
            (&pair.refresh_token, AuthTokenType::Refresh, refresh),
        ] {
            let verified = verifier(NOW).verify(token, kind).unwrap();
            assert_eq!(verified.claims().exp, NOW + i64::from(secs));
        }
    }
}

#[test]
fn compact_jws_rejects_noncanonical_encoding_and_unsupported_headers() {
    let algorithm = JwtAlgorithm::Hs256;
    let token = signed(&claims());
    let (input, tag) = token.rsplit_once('.').unwrap();
    let (header, payload) = input.split_once('.').unwrap();
    let noncanonical = |segment: &str| {
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut changed = segment.as_bytes().to_vec();
        let last = changed.last_mut().unwrap();
        let index = alphabet.iter().position(|byte| byte == last).unwrap();
        *last = alphabet[index + 1]; // Change an unused bit in the final sextet.
        String::from_utf8(changed).unwrap()
    };
    let mut header_json = URL_SAFE_NO_PAD.decode(header).unwrap();
    let mut payload_json = URL_SAFE_NO_PAD.decode(payload).unwrap();
    for json in [&mut header_json, &mut payload_json] {
        while json.len() % 3 != 1 {
            json.push(b' ');
        }
    }
    let hdr_with_tail = URL_SAFE_NO_PAD.encode(header_json);
    let payload_with_tail = URL_SAFE_NO_PAD.encode(payload_json);

    for token in [
        format!(".{payload}.{tag}"),
        format!("{header}..{tag}"),
        format!("{input}."),
        format!("{token}.extra"),
        sign_input(&format!("{header}=.{payload}"), algorithm),
        sign_input(&format!("{header}.{payload}="), algorithm),
        sign_input(
            &format!("{}.{payload}", noncanonical(&hdr_with_tail)),
            algorithm,
        ),
        sign_input(
            &format!("{header}.{}", noncanonical(&payload_with_tail)),
            algorithm,
        ),
        sign_input(&format!("{header}.e30+"), algorithm),
        format!("{token}="),
        format!("{input}.{}", noncanonical(tag)),
        format!("{input}.{}", &tag[..tag.len() - 4]),
    ] {
        assert!(matches!(
            verifier(NOW).verify(&token, AuthTokenType::Refresh),
            Err(AuthError::InvalidToken)
        ));
    }
}

/// The header holds exactly `typ` and `alg`: Forge is the only issuer, so a missing `typ`, any
/// other `typ`, and any other field (`crit`, `b64`, `kid`, an extension) are refused. A known
/// algorithm other than the configured one is `AlgorithmMismatch`, anything else `InvalidToken`.
#[test]
fn the_header_is_exactly_the_one_forge_issues() {
    let algorithm = JwtAlgorithm::Hs256;
    let token = signed(&claims());
    let (input, _) = token.rsplit_once('.').unwrap();
    let (_, payload) = input.split_once('.').unwrap();
    for (raw_header, expected) in [
        ("{}", AuthError::InvalidToken),
        (r#"["JWT","HS256"]"#, AuthError::InvalidToken),
        (r#"{"alg":"HS256"}"#, AuthError::InvalidToken),
        (r#"{"typ":"jwt","alg":"HS256"}"#, AuthError::InvalidToken),
        (r#"{"typ":null,"alg":"HS256"}"#, AuthError::InvalidToken),
        (r#"{"typ":"JWT","alg":null}"#, AuthError::InvalidToken),
        (
            r#"{"typ":"JWT","alg":"HS256","alg":"HS256"}"#,
            AuthError::InvalidToken,
        ),
        (r#"{"typ":"JWT","alg":"none"}"#, AuthError::InvalidToken),
        (r#"{"typ":"JWT","alg":"hs256"}"#, AuthError::InvalidToken),
        (
            r#"{"typ":"JWT","alg":"HS384"}"#,
            AuthError::AlgorithmMismatch,
        ),
        (
            r#"{"typ":"JWT","alg":"RS256"}"#,
            AuthError::AlgorithmMismatch,
        ),
        (
            r#"{"typ":"JWT","alg":"EdDSA"}"#,
            AuthError::AlgorithmMismatch,
        ),
        (
            r#"{"typ":"JWT","alg":"HS256","crit":["custom"],"custom":true}"#,
            AuthError::InvalidToken,
        ),
        (
            r#"{"typ":"JWT","alg":"HS256","crit":[]}"#,
            AuthError::InvalidToken,
        ),
        (
            r#"{"typ":"JWT","alg":"HS256","crit":null}"#,
            AuthError::InvalidToken,
        ),
        (
            r#"{"typ":"JWT","alg":"HS256","b64":false}"#,
            AuthError::InvalidToken,
        ),
        (
            r#"{"typ":"JWT","alg":"HS256","b64":null}"#,
            AuthError::InvalidToken,
        ),
        (
            r#"{"typ":"JWT","alg":"HS256","b64":true}"#,
            AuthError::InvalidToken,
        ),
        (
            r#"{"typ":"JWT","alg":"HS256","kid":"k1"}"#,
            AuthError::InvalidToken,
        ),
        (
            r#"{"typ":"JWT","alg":"HS256","b64":true,"custom":42}"#,
            AuthError::InvalidToken,
        ),
    ] {
        let header = URL_SAFE_NO_PAD.encode(raw_header);
        let token = sign_input(&format!("{header}.{payload}"), algorithm);
        assert_eq!(
            by_variant(verifier(NOW).verify(&token, AuthTokenType::Refresh)),
            Err(discriminant(&expected)),
            "{raw_header}"
        );
    }

    let token = signed(&claims());
    assert!(verifier(NOW).verify(&token, AuthTokenType::Refresh).is_ok());
}

#[test]
fn domain_key_and_version_limits_are_checked() {
    assert!(JwtDomain::new("", "web").is_err());
    assert!(JwtDomain::new("issuer", " ").is_err());
    assert!(JwtDomain::new("i".repeat(257), "web").is_err());
    assert!(JwtDomain::new("issuer", "we\nb").is_err());
    assert_eq!(
        domain().max_token_bytes(),
        JwtDomain::DEFAULT_MAX_TOKEN_BYTES
    );
    assert_eq!(domain().algorithm(), JwtAlgorithm::Hs256);
    assert!(matches!(
        JwtKey::hmac([0; 31]).unwrap_err(),
        AuthError::KeyTooShort
    ));
    assert!(JwtKey::hmac([0; 32]).is_ok());
    let short = JwtVerifier::new(
        JwtKey::hmac([0; 32]).unwrap(),
        domain().with_algorithm(JwtAlgorithm::Hs512),
        JwtLeeway::secs::<0>(),
        Arc::new(fixed(NOW)),
    );
    assert!(matches!(
        short.verify(&signed(&claims()), AuthTokenType::Refresh),
        Err(AuthError::KeyTooShort)
    ));
    assert!(SessionVersion::new(u64::MAX).next().is_err());
    assert_eq!(SessionVersion::new(7).next().unwrap().value(), 8);
}

#[test]
fn access_cannot_carry_a_refresh_identity_and_generation_failures_do_not_leak_pairs() {
    struct FailedIds;
    impl IdSource for FailedIds {
        fn next_id(&self) -> Result<RefreshJti> {
            Err(AuthError::Encoding(super::TokenEncodingError::from(
                super::EncodingStep::Serialize(serde::de::Error::custom("no id")),
            )))
        }
    }
    let mut value = claims();
    value["token_type"] = json!("access");
    assert!(matches!(
        verifier(NOW).verify(&signed(&value), AuthTokenType::Access),
        Err(AuthError::InvalidToken)
    ));
    let failed = clocked(
        JwtKey::hmac(KEY).unwrap(),
        domain(),
        NOW,
        Arc::new(FailedIds),
    );
    assert!(matches!(
        failed.issue(
            "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
                .parse::<AccountPublicId>()
                .unwrap(),
            SessionId::new("s").unwrap(),
            SessionVersion::new(7),
            Restriction::None,
            LIFETIMES,
        ),
        Err(AuthError::Encoding(_))
    ));
}

#[test]
fn all_secret_bearing_debug_and_error_paths_are_redacted() {
    let pair = pair();
    let verified = verifier(NOW)
        .verify(&pair.refresh_token, AuthTokenType::Refresh)
        .unwrap();
    let debug = format!("{pair:?} {verified:?} {:?}", JwtKey::hmac(KEY).unwrap());
    for secret in [
        &pair.access_token,
        &pair.refresh_token,
        &pair.refresh_jti.as_str().to_string(),
    ] {
        assert!(!debug.contains(secret));
    }
}

/// The MAC is checked before any claim is read: a token with a bad signature is
/// `InvalidToken` whatever its claims say, never `IssuerMismatch` or `AudienceMismatch`, so an
/// unauthenticated caller learns nothing about the expected issuer or audience.
#[test]
fn a_bad_signature_is_invalid_before_any_claim_is_read() {
    for (field, value) in [("iss", "other-issuer"), ("aud", "other-audience")] {
        let mut value_claims = claims();
        value_claims[field] = json!(value);
        let token = signed(&value_claims);
        assert_eq!(
            by_variant(verify(&value_claims)),
            Err(discriminant(&if field == "iss" {
                AuthError::IssuerMismatch
            } else {
                AuthError::AudienceMismatch
            })),
            "a correctly signed {field} is classified"
        );
        let (input, tag) = token.rsplit_once('.').unwrap();
        let first = if tag.starts_with('A') { 'B' } else { 'A' };
        let forged = format!("{input}.{first}{}", &tag[1..]);
        assert!(
            matches!(
                verifier(NOW).verify(&forged, AuthTokenType::Refresh),
                Err(AuthError::InvalidToken)
            ),
            "a bad signature with a wrong {field}"
        );
    }
}

/// A correctly signed payload that is not one JSON object of distinct claims is refused: a JSON
/// array (which serde would otherwise read positionally into the claims) and a duplicated claim.
#[test]
fn signed_payloads_must_be_one_object_without_duplicate_claims() {
    let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"HS256"}"#);
    // In `TokenClaims`' field order, so only the object requirement refuses it.
    let c = claims();
    let positional = json!([
        c["sub"],
        c["sid"],
        c["session_version"],
        c["token_type"],
        c["jti"],
        c["restriction"],
        c["iat"],
        c["exp"],
        null,
        c["iss"],
        c["aud"]
    ]);
    let duplicated =
        claims()
            .to_string()
            .replacen('{', r#"{"sub":"5f0c3b1e-8a2d-4c7e-9b1f-2d3e4f5a6b7c","#, 1);
    assert_eq!(duplicated.matches(r#""sub":"#).count(), 2);
    for payload in [positional.to_string(), duplicated] {
        let token = sign_input(
            &format!("{header}.{}", URL_SAFE_NO_PAD.encode(&payload)),
            JwtAlgorithm::Hs256,
        );
        assert!(
            matches!(
                verifier(NOW).verify(&token, AuthTokenType::Refresh),
                Err(AuthError::InvalidToken)
            ),
            "{payload}"
        );
    }
}

/// Forge writes exactly the `TokenClaims` fields, so a correctly signed token with any other
/// claim is refused, while every claim Forge issues (including the optional `nbf`) verifies.
#[test]
fn a_claim_forge_never_issues_is_refused() {
    let mut value = claims();
    value["nbf"] = json!(NOW);
    assert!(verify(&value).is_ok(), "every claim Forge issues");
    for (name, extra) in [
        ("role", json!("admin")),
        ("user_id", json!(42)),
        ("custom", json!({"nested": true})),
        ("NBF", json!(NOW)),
    ] {
        let mut value = claims();
        value[name] = extra;
        assert!(
            matches!(verify(&value), Err(AuthError::InvalidToken)),
            "{name}"
        );
    }
}
