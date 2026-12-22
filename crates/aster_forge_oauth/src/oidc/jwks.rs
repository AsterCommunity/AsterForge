#![expect(
    clippy::map_err_ignore,
    reason = "JWKS errors deliberately collapse library failures to fixed protocol causes"
)]

//! Bounded JWKS parsing, selection, caching and one-shot rotation refresh.

use super::OidcError;
use super::jose::decode_base64url;
use aster_forge_crypto::{SignatureAlgorithm, SignaturePublicKey, SignatureVerifier};
use aster_forge_http::{HttpClient, ResponseBodyError, read_reqwest_body_limited};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::Semaphore;

const MAX_JWKS_BYTES: usize = 1024 * 1024;
const MAX_JWKS_KEYS: usize = 64;
const MAX_CACHED_JWKS_SETS: usize = 64;
const MAX_CONCURRENT_JWKS_FETCHES: usize = 8;
const DEFAULT_JWKS_CACHE_TTL: Duration = Duration::from_hours(1);
const MIN_JWKS_CACHE_TTL: Duration = Duration::from_mins(1);
const MAX_JWKS_CACHE_TTL: Duration = Duration::from_hours(24);
const JWKS_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct JwksCacheKey {
    configured_issuer: String,
    advertised_issuer: String,
    client_id: String,
    jwks_uri: String,
}

impl JwksCacheKey {
    pub(crate) fn new(
        configured_issuer: &str,
        advertised_issuer: &str,
        client_id: &str,
        jwks_uri: &str,
    ) -> Self {
        Self {
            configured_issuer: configured_issuer.to_owned(),
            advertised_issuer: advertised_issuer.to_owned(),
            client_id: client_id.to_owned(),
            jwks_uri: jwks_uri.to_owned(),
        }
    }
}

pub(crate) struct JwksStore {
    caches: Mutex<HashMap<JwksCacheKey, Arc<JwksCache>>>,
    fetch_permits: Arc<Semaphore>,
}

impl JwksStore {
    pub(crate) fn new() -> Self {
        Self {
            caches: Mutex::new(HashMap::new()),
            fetch_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_JWKS_FETCHES)),
        }
    }

    fn cache_for(&self, key: &JwksCacheKey) -> Arc<JwksCache> {
        let mut caches = match self.caches.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !caches.contains_key(key)
            && caches.len() >= MAX_CACHED_JWKS_SETS
            && let Some(evicted) = caches.keys().next().cloned()
        {
            caches.remove(&evicted);
        }
        Arc::clone(caches.entry(key.clone()).or_insert_with(|| {
            Arc::new(JwksCache {
                state: AsyncMutex::new(CacheState::empty()),
                fetch_permits: Arc::clone(&self.fetch_permits),
            })
        }))
    }

    pub(crate) async fn verifier(
        &self,
        key: JwksCacheKey,
        http: &HttpClient,
        algorithm: SignatureAlgorithm,
        key_id: Option<&str>,
    ) -> Result<SignatureVerifier, OidcError> {
        let uri = key.jwks_uri.clone();
        self.cache_for(&key)
            .verifier(&uri, http, algorithm, key_id)
            .await
    }

    pub(crate) async fn key_count(
        &self,
        key: JwksCacheKey,
        http: &HttpClient,
    ) -> Result<usize, OidcError> {
        let uri = key.jwks_uri.clone();
        self.cache_for(&key).key_count(&uri, http).await
    }
}

struct JwksCache {
    state: AsyncMutex<CacheState>,
    fetch_permits: Arc<Semaphore>,
}

struct CacheState {
    keys: Option<ParsedJwks>,
    expires_at: Option<Instant>,
    no_store: bool,
    last_attempt: Option<Instant>,
    last_rotation_refresh: Option<Instant>,
}

struct FetchedJwks {
    jwks: ParsedJwks,
    ttl: Option<Duration>,
}

impl CacheState {
    fn empty() -> Self {
        Self {
            keys: None,
            expires_at: None,
            no_store: false,
            last_attempt: None,
            last_rotation_refresh: None,
        }
    }

    fn fresh(&self, now: Instant) -> bool {
        self.keys.is_some() && self.expires_at.is_some_and(|expires_at| now < expires_at)
    }

    fn may_fetch(&self, now: Instant) -> bool {
        self.last_attempt
            .and_then(|last| now.checked_duration_since(last))
            .is_none_or(|age| age >= JWKS_REFRESH_COOLDOWN)
    }

    fn may_force_refresh(&self, now: Instant) -> bool {
        self.last_rotation_refresh
            .and_then(|last| now.checked_duration_since(last))
            .is_none_or(|age| age >= JWKS_REFRESH_COOLDOWN)
    }
}

impl JwksCache {
    async fn fetch(&self, uri: &str, http: &HttpClient) -> Result<FetchedJwks, OidcError> {
        let _permit = self
            .fetch_permits
            .acquire()
            .await
            .map_err(|_| OidcError::JwksRequest)?;
        fetch_jwks(uri, http).await
    }

    async fn verifier(
        &self,
        uri: &str,
        http: &HttpClient,
        algorithm: SignatureAlgorithm,
        key_id: Option<&str>,
    ) -> Result<SignatureVerifier, OidcError> {
        let mut state = self.state.lock().await;
        let now = Instant::now();
        let mut fetched_for_request = false;
        if !state.fresh(now) {
            state.keys = None;
            state.expires_at = None;
            if !state.no_store && !state.may_fetch(now) {
                return Err(OidcError::JwksRefreshThrottled);
            }
            let fetched = self.fetch(uri, http).await;
            state.last_attempt = Some(Instant::now());
            let fetched = match fetched {
                Ok(fetched) => fetched,
                Err(error) => {
                    state.no_store = false;
                    return Err(error);
                }
            };
            let expires_at = fetched.ttl.and_then(|ttl| Instant::now().checked_add(ttl));
            state.no_store = fetched.ttl.is_none();
            state.keys = Some(fetched.jwks);
            state.expires_at = expires_at;
            fetched_for_request = true;
        }

        let first = select(
            state.keys.as_ref().ok_or(OidcError::JwksKeyNotFound)?,
            algorithm,
            key_id,
        )?;
        match first {
            Selection::Verifier(verifier) => return Ok(verifier),
            Selection::Fail(OidcError::JwksKeyNotFound) if !fetched_for_request => {}
            Selection::Fail(error) => return Err(error),
        }

        let refresh_now = Instant::now();
        if !state.may_force_refresh(refresh_now) {
            return Err(OidcError::JwksRefreshThrottled);
        }
        let fetched = self.fetch(uri, http).await;
        state.last_rotation_refresh = Some(Instant::now());
        let fetched = match fetched {
            Ok(fetched) => fetched,
            Err(error) => {
                state.no_store = false;
                return Err(error);
            }
        };
        let expires_at = fetched.ttl.and_then(|ttl| Instant::now().checked_add(ttl));
        state.no_store = fetched.ttl.is_none();
        state.keys = Some(fetched.jwks);
        state.expires_at = expires_at;
        match select(
            state.keys.as_ref().ok_or(OidcError::JwksKeyNotFound)?,
            algorithm,
            key_id,
        )? {
            Selection::Verifier(verifier) => Ok(verifier),
            Selection::Fail(error) => Err(error),
        }
    }

    async fn key_count(&self, uri: &str, http: &HttpClient) -> Result<usize, OidcError> {
        let mut state = self.state.lock().await;
        let now = Instant::now();
        if !state.fresh(now) {
            state.keys = None;
            state.expires_at = None;
            if !state.no_store && !state.may_fetch(now) {
                return Err(OidcError::JwksRefreshThrottled);
            }
            let fetched = self.fetch(uri, http).await;
            state.last_attempt = Some(Instant::now());
            let fetched = match fetched {
                Ok(fetched) => fetched,
                Err(error) => {
                    state.no_store = false;
                    return Err(error);
                }
            };
            let expires_at = fetched.ttl.and_then(|ttl| Instant::now().checked_add(ttl));
            state.no_store = fetched.ttl.is_none();
            state.keys = Some(fetched.jwks);
            state.expires_at = expires_at;
        }
        state
            .keys
            .as_ref()
            .map(|keys| keys.count)
            .ok_or(OidcError::JwksKeyNotFound)
    }
}

#[derive(Clone)]
struct ParsedJwks {
    keys: Vec<Jwk>,
    count: usize,
}

#[derive(Clone)]
struct Jwk {
    key_id: Option<String>,
    algorithm: Option<SignatureAlgorithm>,
    material: JwkMaterial,
}

#[derive(Clone)]
enum JwkMaterial {
    Rsa(SignaturePublicKey),
    P256(SignaturePublicKey),
    P384(SignaturePublicKey),
    Ed25519(SignaturePublicKey),
}

impl JwkMaterial {
    fn public_key(&self) -> SignaturePublicKey {
        match self {
            Self::Rsa(key) | Self::P256(key) | Self::P384(key) | Self::Ed25519(key) => key.clone(),
        }
    }

    fn compatible(&self, algorithm: SignatureAlgorithm) -> bool {
        matches!(
            (self, algorithm),
            (
                Self::Rsa(_),
                SignatureAlgorithm::Rs256 | SignatureAlgorithm::Ps256
            ) | (Self::P256(_), SignatureAlgorithm::Es256)
                | (Self::P384(_), SignatureAlgorithm::Es384)
                | (Self::Ed25519(_), SignatureAlgorithm::EdDsa)
        )
    }
}

enum Selection {
    Verifier(SignatureVerifier),
    Fail(OidcError),
}

fn select(
    jwks: &ParsedJwks,
    algorithm: SignatureAlgorithm,
    key_id: Option<&str>,
) -> Result<Selection, OidcError> {
    let mut candidates = jwks.keys.iter().filter(|key| {
        key.algorithm.is_none_or(|allowed| allowed == algorithm)
            && key.material.compatible(algorithm)
            && key_id.is_none_or(|key_id| key.key_id.as_deref() == Some(key_id))
    });
    let Some(candidate) = candidates.next() else {
        return Ok(Selection::Fail(OidcError::JwksKeyNotFound));
    };
    if candidates.next().is_some() {
        return Ok(Selection::Fail(OidcError::JwksAmbiguousKey));
    }
    let verifier = SignatureVerifier::new(algorithm, candidate.material.public_key())
        .map_err(|_| OidcError::JwksInvalidKey)?;
    Ok(Selection::Verifier(verifier))
}

async fn fetch_jwks(uri: &str, http: &HttpClient) -> Result<FetchedJwks, OidcError> {
    let response = http
        .get(uri)
        .header("accept", "application/jwk-set+json, application/json")
        .send()
        .await
        .map_err(|_| OidcError::JwksRequest)?;
    if !response.status().is_success() {
        return Err(OidcError::JwksStatus(response.status().as_u16()));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok());
    if !has_json_content_type(content_type) {
        return Err(OidcError::InvalidJwks);
    }
    let cache_control = response
        .headers()
        .get_all("cache-control")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let ttl = jwks_cache_ttl(cache_control.iter().map(String::as_str));
    let body = read_reqwest_body_limited(response, MAX_JWKS_BYTES)
        .await
        .map_err(|error| match error {
            ResponseBodyError::TooLarge { .. } => OidcError::JwksTooLarge,
            ResponseBodyError::Read(_) => OidcError::JwksRequest,
        })?;
    Ok(FetchedJwks {
        jwks: parse_jwks(&body)?,
        ttl,
    })
}

fn jwks_cache_ttl<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<Duration> {
    let mut max_age = None;
    for header in values {
        for directive in header.split(',') {
            let directive = directive.trim();
            let (name, value) = directive.split_once('=').unwrap_or((directive, ""));
            let name = name.trim();
            if name.eq_ignore_ascii_case("no-store") || name.eq_ignore_ascii_case("no-cache") {
                return None;
            }
            if name.eq_ignore_ascii_case("max-age")
                && let Ok(seconds) = value.trim().trim_matches('"').parse::<u64>()
            {
                max_age = Some(Duration::from_secs(seconds));
            }
        }
    }
    let ttl = max_age.unwrap_or(DEFAULT_JWKS_CACHE_TTL);
    Some(ttl.clamp(MIN_JWKS_CACHE_TTL, MAX_JWKS_CACHE_TTL))
}

fn has_json_content_type(value: Option<&str>) -> bool {
    value
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|value| {
            value.eq_ignore_ascii_case("application/json")
                || value.eq_ignore_ascii_case("application/jwk-set+json")
        })
}

fn parse_jwks(body: &[u8]) -> Result<ParsedJwks, OidcError> {
    let value = crate::json::parse(body, 32).ok_or(OidcError::InvalidJwks)?;
    let object = value.as_object().ok_or(OidcError::InvalidJwks)?;
    let keys_value = object
        .get("keys")
        .and_then(serde_json::Value::as_array)
        .ok_or(OidcError::InvalidJwks)?;
    if keys_value.is_empty() || keys_value.len() > MAX_JWKS_KEYS {
        return Err(OidcError::InvalidJwks);
    }
    let mut keys = Vec::with_capacity(keys_value.len());
    for value in keys_value {
        if let Some(key) = parse_jwk(value)? {
            keys.push(key);
        }
    }
    Ok(ParsedJwks {
        keys,
        count: keys_value.len(),
    })
}

#[cfg(feature = "test-support")]
pub(crate) fn fuzz_parse_jwks(body: &[u8]) -> bool {
    parse_jwks(body).is_ok()
}

#[cfg(feature = "test-support")]
pub(crate) fn fuzz_parse_jwk(body: &[u8]) -> bool {
    crate::json::parse(body, 32).is_some_and(|value| parse_jwk(&value).is_ok())
}

#[expect(
    clippy::too_many_lines,
    reason = "one branch is kept together so the complete strict JWK rejection table stays auditable"
)]
fn parse_jwk(value: &serde_json::Value) -> Result<Option<Jwk>, OidcError> {
    let object = value.as_object().ok_or(OidcError::InvalidJwks)?;
    if ["d", "p", "q", "dp", "dq", "qi", "oth", "k"]
        .into_iter()
        .any(|private| object.contains_key(private))
    {
        return Err(OidcError::InvalidJwks);
    }
    let key_id = match object.get("kid") {
        None => None,
        Some(serde_json::Value::String(value))
            if !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control) =>
        {
            Some(value.clone())
        }
        Some(_) => return Err(OidcError::InvalidJwks),
    };
    let use_value = match object.get("use") {
        None => None,
        Some(serde_json::Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err(OidcError::InvalidJwks),
    };
    if use_value.is_some_and(|value| value != "sig") {
        return Ok(None);
    }
    match object.get("key_ops") {
        None => {}
        Some(serde_json::Value::Array(operations)) => {
            if operations.len() > 16 {
                return Err(OidcError::InvalidJwks);
            }
            let mut verify_only = operations.len() == 1;
            for operation in operations {
                let operation = operation.as_str().ok_or(OidcError::InvalidJwks)?;
                verify_only &= operation == "verify";
            }
            if !verify_only {
                return Ok(None);
            }
        }
        Some(_) => return Err(OidcError::InvalidJwks),
    }
    let algorithm = match object.get("alg") {
        None => None,
        Some(serde_json::Value::String(value)) => match SignatureAlgorithm::from_jose_name(value) {
            Ok(algorithm) => Some(algorithm),
            Err(_) => return Ok(None),
        },
        Some(_) => return Err(OidcError::InvalidJwks),
    };
    let key_type = object
        .get("kty")
        .and_then(serde_json::Value::as_str)
        .ok_or(OidcError::InvalidJwks)?;
    let material = match key_type {
        "RSA" => {
            let modulus = jwk_integer(object, "n")?;
            let exponent = jwk_integer(object, "e")?;
            let bits = rsa_modulus_bits(&modulus)?;
            if !(2048..=8192).contains(&bits) || exponent.len() > 5 {
                return Err(OidcError::InvalidJwks);
            }
            JwkMaterial::Rsa(SignaturePublicKey::Rsa { modulus, exponent })
        }
        "EC" => {
            let curve = object
                .get("crv")
                .and_then(serde_json::Value::as_str)
                .ok_or(OidcError::InvalidJwks)?;
            match curve {
                "P-256" => {
                    let (x, y) = (jwk_bytes(object, "x")?, jwk_bytes(object, "y")?);
                    if x.len() != 32 || y.len() != 32 {
                        return Err(OidcError::InvalidJwks);
                    }
                    JwkMaterial::P256(SignaturePublicKey::P256 { x, y })
                }
                "P-384" => {
                    let (x, y) = (jwk_bytes(object, "x")?, jwk_bytes(object, "y")?);
                    if x.len() != 48 || y.len() != 48 {
                        return Err(OidcError::InvalidJwks);
                    }
                    JwkMaterial::P384(SignaturePublicKey::P384 { x, y })
                }
                _ if algorithm.is_some() => return Err(OidcError::InvalidJwks),
                _ => return Ok(None),
            }
        }
        "OKP" => {
            let curve = object
                .get("crv")
                .and_then(serde_json::Value::as_str)
                .ok_or(OidcError::InvalidJwks)?;
            if curve != "Ed25519" {
                return if algorithm.is_some() {
                    Err(OidcError::InvalidJwks)
                } else {
                    Ok(None)
                };
            }
            let public = jwk_bytes(object, "x")?;
            if public.len() != 32 {
                return Err(OidcError::InvalidJwks);
            }
            JwkMaterial::Ed25519(SignaturePublicKey::Ed25519(public))
        }
        _ if algorithm.is_some() => return Err(OidcError::InvalidJwks),
        _ => return Ok(None),
    };
    if let Some(algorithm) = algorithm
        && !material.compatible(algorithm)
    {
        return Err(OidcError::InvalidJwks);
    }
    Ok(Some(Jwk {
        key_id,
        algorithm,
        material,
    }))
}

fn jwk_integer(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &'static str,
) -> Result<Vec<u8>, OidcError> {
    let bytes = jwk_bytes(object, field)?;
    if bytes.first() == Some(&0) {
        return Err(OidcError::InvalidJwks);
    }
    Ok(bytes)
}

fn jwk_bytes(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &'static str,
) -> Result<Vec<u8>, OidcError> {
    let encoded = object
        .get(field)
        .and_then(serde_json::Value::as_str)
        .ok_or(OidcError::InvalidJwks)?;
    let bytes = decode_base64url(encoded, 2048).ok_or(OidcError::InvalidJwks)?;
    if bytes.is_empty() {
        return Err(OidcError::InvalidJwks);
    }
    Ok(bytes)
}

fn rsa_modulus_bits(modulus: &[u8]) -> Result<usize, OidcError> {
    let first = modulus.first().ok_or(OidcError::InvalidJwks)?;
    let leading = usize::try_from(first.leading_zeros()).map_err(|_| OidcError::InvalidJwks)?;
    let top_bits = 8_usize.checked_sub(leading).ok_or(OidcError::InvalidJwks)?;
    modulus
        .len()
        .checked_sub(1)
        .and_then(|bytes| bytes.checked_mul(8))
        .and_then(|bits| bits.checked_add(top_bits))
        .ok_or(OidcError::InvalidJwks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    fn integer(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    #[test]
    fn jwks_rejects_duplicates_private_material_weak_rsa_and_bad_shapes() {
        let duplicate = br#"{"keys":[],"keys":[]}"#;
        assert_eq!(parse_jwks(duplicate).err().unwrap(), OidcError::InvalidJwks);
        assert_eq!(
            parse_jwks(br#"{"keys":[]}"#).err().unwrap(),
            OidcError::InvalidJwks
        );
        let private = serde_json::json!({
            "keys": [{
                "kty": "OKP", "crv": "Ed25519", "x": integer(&[7; 32]), "d": integer(&[8; 32])
            }]
        });
        assert_eq!(
            parse_jwks(private.to_string().as_bytes()).err().unwrap(),
            OidcError::InvalidJwks
        );
        let weak_rsa = serde_json::json!({
            "keys": [{
                "kty": "RSA",
                "n": integer(&[0x80; 128]),
                "e": integer(&[1, 0, 1])
            }]
        });
        assert_eq!(
            parse_jwks(weak_rsa.to_string().as_bytes()).err().unwrap(),
            OidcError::InvalidJwks
        );
        for malformed in [
            serde_json::json!({"keys": [{"kty": "RSA", "n": "AA", "e": "AQAB"}]}),
            serde_json::json!({"keys": [{"kty": "EC", "crv": "P-256", "x": integer(&[1; 31]), "y": integer(&[1; 32])}]}),
            serde_json::json!({"keys": [{"kty": "OKP", "crv": "Ed25519", "x": integer(&[1; 31])}]}),
            serde_json::json!({"keys": [{"kty": "oct", "k": integer(&[1; 32])}]}),
        ] {
            assert_eq!(
                parse_jwks(malformed.to_string().as_bytes()).err().unwrap(),
                OidcError::InvalidJwks,
                "{malformed}"
            );
        }
    }

    #[test]
    fn encryption_keys_are_ignored_while_algorithm_and_usage_constraints_remain() {
        let encryption = serde_json::json!({
            "keys": [{
                "kty": "RSA", "n": integer(&[1; 256]), "e": integer(&[1, 0, 1]), "use": "enc"
            }]
        });
        assert_eq!(
            parse_jwks(encryption.to_string().as_bytes()).unwrap().count,
            1
        );
        assert!(
            parse_jwks(encryption.to_string().as_bytes())
                .unwrap()
                .keys
                .is_empty()
        );
        let unsupported = serde_json::json!({
            "keys": [{"kty": "OKP", "crv": "Ed25519", "x": integer(&[1; 32]), "alg": "HS256"}]
        });
        assert!(
            parse_jwks(unsupported.to_string().as_bytes())
                .unwrap()
                .keys
                .is_empty()
        );
        for key_ops in [
            serde_json::json!(["verify", "sign"]),
            serde_json::json!(["verify", "encrypt"]),
            serde_json::json!(["verify", "verify"]),
            serde_json::json!(["sign"]),
        ] {
            let key = serde_json::json!({
                "keys": [{
                    "kty": "OKP", "crv": "Ed25519", "x": integer(&[1; 32]), "key_ops": key_ops
                }]
            });
            assert!(
                parse_jwks(key.to_string().as_bytes())
                    .unwrap()
                    .keys
                    .is_empty()
            );
        }
        let verify_only = serde_json::json!({
            "keys": [{
                "kty": "OKP", "crv": "Ed25519", "x": integer(&[1; 32]), "key_ops": ["verify"]
            }]
        });
        assert_eq!(
            parse_jwks(verify_only.to_string().as_bytes())
                .unwrap()
                .keys
                .len(),
            1
        );
    }

    #[test]
    fn jwks_cache_ttl_obeys_cache_control_and_bounds() {
        assert_eq!(jwks_cache_ttl([]), Some(DEFAULT_JWKS_CACHE_TTL));
        assert_eq!(
            jwks_cache_ttl(["public, max-age=10"]),
            Some(MIN_JWKS_CACHE_TTL)
        );
        assert_eq!(jwks_cache_ttl(["max-age=60"]), Some(Duration::from_mins(1)));
        assert_eq!(
            jwks_cache_ttl(["max-age=86400"]),
            Some(Duration::from_hours(24))
        );
        assert_eq!(
            jwks_cache_ttl(["max-age=999999999"]),
            Some(MAX_JWKS_CACHE_TTL)
        );
        assert_eq!(jwks_cache_ttl(["no-store, max-age=3600"]), None);
        assert_eq!(jwks_cache_ttl(["private, no-cache"]), None);
    }

    #[test]
    fn cache_key_is_scoped_and_capacity_evicts_only_one_entry() {
        let first = JwksCacheKey::new("issuer-a", "issuer-a", "client-a", "https://issuer/jwks");
        let other_client =
            JwksCacheKey::new("issuer-a", "issuer-a", "client-b", "https://issuer/jwks");
        let other_uri = JwksCacheKey::new(
            "issuer-a",
            "issuer-a",
            "client-a",
            "https://issuer/jwks?tenant=b",
        );
        assert_ne!(first, other_client);
        assert_ne!(first, other_uri);

        let store = JwksStore::new();
        for index in 0..=MAX_CACHED_JWKS_SETS {
            let key = JwksCacheKey::new(
                &format!("issuer-{index}"),
                &format!("issuer-{index}"),
                "client",
                &format!("https://issuer-{index}/jwks"),
            );
            let _ = store.cache_for(&key);
        }
        let caches = store.caches.lock().unwrap();
        assert_eq!(caches.len(), MAX_CACHED_JWKS_SETS);
    }

    #[test]
    fn fixed_width_ec_and_okp_coordinates_may_start_with_zero() {
        let ec = serde_json::json!({
            "keys": [{
                "kty": "EC", "crv": "P-256",
                "x": integer(&[0; 32]),
                "y": integer(&[1; 32])
            }]
        });
        assert_eq!(parse_jwks(ec.to_string().as_bytes()).unwrap().keys.len(), 1);

        let ed25519 = (0_u32..65_536)
            .find_map(|counter| {
                let mut hasher = aster_forge_crypto::Sha256Hasher::new();
                hasher.update(&counter.to_be_bytes());
                let key =
                    aster_forge_crypto::SignatureTestKey::ed25519_from_seed(hasher.finalize())
                        .ok()?;
                match key.public_key() {
                    aster_forge_crypto::SignaturePublicKey::Ed25519(bytes)
                        if bytes.first() == Some(&0) =>
                    {
                        Some(bytes.clone())
                    }
                    aster_forge_crypto::SignaturePublicKey::Rsa { .. }
                    | aster_forge_crypto::SignaturePublicKey::P256 { .. }
                    | aster_forge_crypto::SignaturePublicKey::P384 { .. }
                    | aster_forge_crypto::SignaturePublicKey::Ed25519(_) => None,
                }
            })
            .unwrap();
        let okp = serde_json::json!({
            "keys": [{ "kty": "OKP", "crv": "Ed25519", "x": integer(&ed25519) }]
        });
        assert_eq!(
            parse_jwks(okp.to_string().as_bytes()).unwrap().keys.len(),
            1
        );
    }
}
