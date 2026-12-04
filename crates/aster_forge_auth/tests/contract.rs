//! Signed-wire, resource, namespace, time and redaction contracts; no wall-clock sleeps.
use aster_forge_auth::*;
use aster_forge_crypto::{hmac_sha256, hmac_sha384, hmac_sha512};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::sync::Arc;

const NOW: i64 = 1_700_000_000;
const KEY: &[u8] = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
struct TestIds;
impl IdSource for TestIds {
    fn next_id(&self) -> Result<RefreshJti> {
        RefreshJti::new("refresh-jti-secret")
    }
}
fn policy() -> JwtPolicy {
    JwtPolicy::new("issuer", "local-web", 60, 600).unwrap()
}
fn signer(at: i64) -> JwtSigner {
    JwtSigner::new(
        JwtKey::hmac(KEY).unwrap(),
        policy(),
        Arc::new(FixedClock::new(at)),
        Arc::new(TestIds),
    )
}
fn verifier(at: i64) -> JwtVerifier {
    JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        policy(),
        Arc::new(FixedClock::new(at)),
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
        )
        .unwrap()
}
fn claims() -> Value {
    json!({"sub":"dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741","sid":"session-1","session_version":7,"token_type":"refresh","jti":"refresh-jti-secret","restriction":"none","iat":NOW,"exp":NOW+600,"iss":"issuer","aud":"local-web"})
}
fn sign_input(input: &str, algorithm: JwtAlgorithm) -> String {
    let tag = match algorithm {
        JwtAlgorithm::Hs256 => URL_SAFE_NO_PAD.encode(hmac_sha256(KEY, input.as_bytes()).unwrap()),
        JwtAlgorithm::Hs384 => URL_SAFE_NO_PAD.encode(hmac_sha384(KEY, input.as_bytes()).unwrap()),
        JwtAlgorithm::Hs512 => URL_SAFE_NO_PAD.encode(hmac_sha512(KEY, input.as_bytes()).unwrap()),
    };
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
            assert_eq!(
                verifier(NOW).verify(&pair.access_token, AuthTokenType::Refresh),
                Err(AuthError::WrongTokenType)
            );
            assert_eq!(
                verifier(NOW).verify(&pair.refresh_token, AuthTokenType::Access),
                Err(AuthError::WrongTokenType)
            );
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
        assert_eq!(verify(&value), Err(AuthError::InvalidToken), "{bad}");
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
        assert_eq!(verify(&value), Err(error), "{field}");
    }
    let old = json!({"sub":"42","user_id":42,"session_version":7,"token_type":"refresh","password_change":false,"jti":"old","exp":NOW+600});
    assert!(verify(&old).is_err());
}

#[test]
fn key_and_algorithm_are_checked_even_for_validly_signed_tokens() {
    let token = signed(&claims());
    let wrong = JwtVerifier::new(
        JwtKey::hmac([b'z'; 64]).unwrap(),
        policy(),
        Arc::new(FixedClock::new(NOW)),
    );
    assert_eq!(
        wrong.verify(&token, AuthTokenType::Refresh),
        Err(AuthError::InvalidToken)
    );
    for (algorithm, name) in [
        (JwtAlgorithm::Hs256, "HS256"),
        (JwtAlgorithm::Hs384, "HS384"),
        (JwtAlgorithm::Hs512, "HS512"),
    ] {
        let header = URL_SAFE_NO_PAD.encode(json!({"alg": name}).to_string());
        let payload = URL_SAFE_NO_PAD.encode(claims().to_string());
        let token = sign_input(&format!("{header}.{payload}"), algorithm);
        let validator = JwtVerifier::new(
            JwtKey::hmac(KEY).unwrap(),
            policy().with_algorithm(algorithm),
            Arc::new(FixedClock::new(NOW)),
        );
        assert!(validator.verify(&token, AuthTokenType::Refresh).is_ok());
        if algorithm != JwtAlgorithm::Hs256 {
            assert_eq!(
                verifier(NOW).verify(&token, AuthTokenType::Refresh),
                Err(AuthError::AlgorithmMismatch)
            );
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
    assert_eq!(
        verifier(NOW + 60).verify(&pair.access_token, AuthTokenType::Access),
        Err(AuthError::Expired)
    );
    let skew = JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        policy().with_leeway(5).unwrap(),
        Arc::new(FixedClock::new(NOW + 64)),
    );
    assert!(
        skew.verify(&pair.access_token, AuthTokenType::Access)
            .is_ok()
    );
    let skew_end = JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        policy().with_leeway(5).unwrap(),
        Arc::new(FixedClock::new(NOW + 65)),
    );
    assert_eq!(
        skew_end.verify(&pair.access_token, AuthTokenType::Access),
        Err(AuthError::Expired)
    );
    let mut value = claims();
    value["nbf"] = json!(NOW + 1);
    assert_eq!(verify(&value), Err(AuthError::NotYetValid));
    assert!(
        verifier(NOW + 1)
            .verify(&signed(&value), AuthTokenType::Refresh)
            .is_ok()
    );
    value = claims();
    value["iat"] = json!(NOW + 1);
    assert_eq!(verify(&value), Err(AuthError::NotYetValid));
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
        assert_eq!(verify(&value), Err(AuthError::InvalidToken));
    }
    assert_eq!(
        signer(-1).issue(
            "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
                .parse::<AccountPublicId>()
                .unwrap(),
            SessionId::new("s").unwrap(),
            SessionVersion::new(1),
            Restriction::None
        ),
        Err(AuthError::InvalidPolicy)
    );
    assert_eq!(
        signer(i64::MAX - 10).issue(
            "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
                .parse::<AccountPublicId>()
                .unwrap(),
            SessionId::new("s").unwrap(),
            SessionVersion::new(1),
            Restriction::None
        ),
        Err(AuthError::InvalidPolicy)
    );
    let mut value = claims();
    value["iat"] = json!(i64::MAX - 100);
    value["exp"] = json!(i64::MAX);
    let edge = JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        policy().with_leeway(10).unwrap(),
        Arc::new(FixedClock::new(i64::MAX)),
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
    assert_eq!(
        verifier(NOW).verify(&"x".repeat(16385), AuthTokenType::Access),
        Err(AuthError::TokenTooLarge)
    );
    let pair = pair();
    let boundary = pair.refresh_token.len();
    let exact = JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        policy().with_max_token_bytes(boundary).unwrap(),
        Arc::new(FixedClock::new(NOW)),
    );
    assert!(
        exact
            .verify(&pair.refresh_token, AuthTokenType::Refresh)
            .is_ok()
    );
    let too_small = JwtVerifier::new(
        JwtKey::hmac(KEY).unwrap(),
        policy().with_max_token_bytes(boundary - 1).unwrap(),
        Arc::new(FixedClock::new(NOW)),
    );
    assert_eq!(
        too_small.verify(&pair.refresh_token, AuthTokenType::Refresh),
        Err(AuthError::TokenTooLarge)
    );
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
        assert_eq!(
            verifier(NOW).verify(&token, AuthTokenType::Refresh),
            Err(AuthError::InvalidToken)
        );
    }

    for (raw_header, expected) in [
        ("{}", AuthError::InvalidToken),
        (r#"["HS256"]"#, AuthError::InvalidToken),
        (r#"{"alg":null}"#, AuthError::InvalidToken),
        (r#"{"alg":"HS256","alg":"HS256"}"#, AuthError::InvalidToken),
        (r#"{"alg":"none"}"#, AuthError::InvalidToken),
        (r#"{"alg":"hs256"}"#, AuthError::InvalidToken),
        (r#"{"alg":"HS384"}"#, AuthError::AlgorithmMismatch),
        (
            r#"{"alg":"HS256","crit":["custom"],"custom":true}"#,
            AuthError::InvalidToken,
        ),
        (r#"{"alg":"HS256","crit":[]}"#, AuthError::InvalidToken),
        (r#"{"alg":"HS256","crit":null}"#, AuthError::InvalidToken),
        (r#"{"alg":"HS256","b64":false}"#, AuthError::InvalidToken),
        (r#"{"alg":"HS256","b64":null}"#, AuthError::InvalidToken),
    ] {
        let header = URL_SAFE_NO_PAD.encode(raw_header);
        let token = sign_input(&format!("{header}.{payload}"), algorithm);
        assert_eq!(
            verifier(NOW).verify(&token, AuthTokenType::Refresh),
            Err(expected),
            "{raw_header}"
        );
    }

    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","b64":true,"custom":42}"#);
    let token = sign_input(&format!("{header}.{payload}"), algorithm);
    assert!(verifier(NOW).verify(&token, AuthTokenType::Refresh).is_ok());
    for limit in [token.len() - 1, token.len(), token.len() + 1] {
        let verifier = JwtVerifier::new(
            JwtKey::hmac(KEY).unwrap(),
            policy().with_max_token_bytes(limit).unwrap(),
            Arc::new(FixedClock::new(NOW)),
        );
        let result = verifier.verify(&token, AuthTokenType::Refresh);
        if limit < token.len() {
            assert_eq!(result, Err(AuthError::TokenTooLarge));
        } else {
            assert!(result.is_ok());
        }
    }
}

#[test]
fn policy_key_budget_and_version_limits_are_checked() {
    assert!(JwtPolicy::new("", "web", 1, 1).is_err());
    assert!(JwtPolicy::new("issuer", " ", 1, 1).is_err());
    assert!(JwtPolicy::new("issuer", "web", 0, 1).is_err());
    assert!(JwtPolicy::new("issuer", "web", u64::MAX, 1).is_err());
    assert!(policy().with_leeway(u64::MAX).is_err());
    assert!(policy().with_max_token_bytes(0).is_err());
    assert_eq!(JwtKey::hmac([0; 31]).unwrap_err(), AuthError::KeyTooShort);
    assert!(JwtKey::hmac([0; 32]).is_ok());
    let short = JwtVerifier::new(
        JwtKey::hmac([0; 32]).unwrap(),
        policy().with_algorithm(JwtAlgorithm::Hs512),
        Arc::new(FixedClock::new(NOW)),
    );
    assert_eq!(
        short.verify(&signed(&claims()), AuthTokenType::Refresh),
        Err(AuthError::KeyTooShort)
    );
    assert!(SessionVersion::new(u64::MAX).next().is_err());
    assert_eq!(SessionVersion::new(7).next().unwrap().value(), 8);
}

#[test]
fn access_cannot_carry_a_refresh_identity_and_generation_failures_do_not_leak_pairs() {
    struct FailedIds;
    impl IdSource for FailedIds {
        fn next_id(&self) -> Result<RefreshJti> {
            Err(AuthError::Encoding)
        }
    }
    let mut value = claims();
    value["token_type"] = json!("access");
    assert_eq!(
        verifier(NOW).verify(&signed(&value), AuthTokenType::Access),
        Err(AuthError::InvalidToken)
    );
    let failed = JwtSigner::new(
        JwtKey::hmac(KEY).unwrap(),
        policy(),
        Arc::new(FixedClock::new(NOW)),
        Arc::new(FailedIds),
    );
    assert_eq!(
        failed.issue(
            "dbf9a5ac-a36a-4bfb-8d65-4e9a8954b741"
                .parse::<AccountPublicId>()
                .unwrap(),
            SessionId::new("s").unwrap(),
            SessionVersion::new(7),
            Restriction::None
        ),
        Err(AuthError::Encoding)
    );
}

#[test]
fn all_secret_bearing_debug_and_error_paths_are_redacted() {
    let pair = pair();
    let verified = verifier(NOW)
        .verify(&pair.refresh_token, AuthTokenType::Refresh)
        .unwrap();
    let debug = format!(
        "{pair:?} {verified:?} {:?} {:?}",
        JwtKey::hmac(KEY).unwrap(),
        RefreshError::Store("sensitive db input")
    );
    for secret in [
        &pair.access_token,
        &pair.refresh_token,
        &pair.refresh_jti.as_str().to_string(),
        &"sensitive db input".to_string(),
    ] {
        assert!(!debug.contains(secret));
    }
    assert!(!format!("{}", RefreshError::Store("sensitive db input")).contains("sensitive"));
}
