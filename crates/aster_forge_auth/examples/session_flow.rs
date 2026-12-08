//! Executable product-port fixture for issuance, authentication, refresh, replay and shutdown.
//! This in-memory store demonstrates atomic results, not a production persistence schema.
use aster_forge_auth::{
    AccountPublicId, AuthError, AuthTokenType, ClientContext, JwtDomain, JwtKey, JwtLeeway,
    JwtSigner, JwtVerifier, RandomIdSource, RefreshCoordinator, RefreshDecision, RefreshOutcome,
    RefreshPolicy, RefreshRejection, RefreshRotationRequest, RefreshSession, RefreshSessionStore,
    RefreshStoreOutcome, RefreshTokenService, Restriction, Result, SessionId, SessionVersion,
    TokenLifetime, TokenLifetimes, classify_refresh,
};
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_utils::time::{SystemClock, TimeSource};
use async_trait::async_trait;
use std::{
    error::Error,
    sync::{Arc, Mutex},
};

struct Store {
    state: Mutex<(SessionVersion, Option<RefreshSession>)>,
    clock: Clock,
}
impl Store {
    fn transition(
        &self,
        request: &RefreshRotationRequest,
        rotate: bool,
    ) -> Result<RefreshStoreOutcome> {
        let mut state = self.state.lock().map_err(|_| AuthError::InvalidPolicy)?;
        // The decision time is the store's own reading, after its lock: a database store reads
        // `clock.now(&locked_account_row)`; this in-memory fixture's lock is the mutex above.
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(|_| AuthError::InvalidPolicy)?
            .timestamp();
        if state.0 != request.session_version {
            return Ok(RefreshStoreOutcome::Rejected(RefreshRejection::Unavailable));
        }
        match classify_refresh(request, state.1.as_ref(), now) {
            RefreshDecision::Rotate if rotate => {
                if let Some(session) = &mut state.1 {
                    session.previous_refresh_jti = Some(session.current_refresh_jti.clone());
                    session.current_refresh_jti = request.next_refresh_jti.clone();
                    session.refresh_expires_at = request.next_refresh_expires_at;
                    session.last_seen_at = now;
                    session.client = request.client.clone();
                }
                Ok(RefreshStoreOutcome::Rotated)
            }
            RefreshDecision::Rotate => Err(AuthError::InvalidPolicy),
            RefreshDecision::Reject(reason) => {
                if reason == RefreshRejection::ReuseDetected {
                    state.0 = state.0.next()?;
                    state.1 = None;
                }
                Ok(RefreshStoreOutcome::Rejected(reason))
            }
        }
    }
}
#[async_trait]
impl RefreshSessionStore for Store {
    type Error = AuthError;
    async fn rotate_refresh(
        &self,
        request: &RefreshRotationRequest,
    ) -> Result<RefreshStoreOutcome> {
        self.transition(request, true)
    }
    async fn resolve_conflict(&self, request: &RefreshRotationRequest) -> Result<RefreshRejection> {
        match self.transition(request, false)? {
            RefreshStoreOutcome::Rejected(reason) => Ok(reason),
            _ => Err(AuthError::InvalidPolicy),
        }
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn Error>> {
    let source: Arc<dyn TimeSource> = Arc::new(SystemClock);
    let clock = Clock::new(source.clone());
    let domain = JwtDomain::new("example-product", "local-web")?;
    // A product reads them from its live configuration for each issuance.
    let lifetimes = TokenLifetimes {
        access: TokenLifetime::secs::<900>(),
        refresh: TokenLifetime::secs::<604_800>(),
    };
    let key = JwtKey::hmac([42; 32])?; // Fixture only; products load independent high-entropy keys.
    let signer = JwtSigner::new(
        key.clone(),
        domain.clone(),
        source.clone(),
        Arc::new(RandomIdSource),
    );
    let verifier = JwtVerifier::new(key, domain, JwtLeeway::secs::<0>(), source);
    // The account's public id from the product's column; never its internal id.
    let subject = AccountPublicId::generate();
    let sid = SessionId::new("session-1")?;
    let version = SessionVersion::new(1);
    let pair = signer.issue(subject, sid.clone(), version, Restriction::None, lifetimes)?;
    let store = Arc::new(Store {
        state: Mutex::new((
            version,
            Some(RefreshSession {
                subject,
                session_id: sid,
                current_refresh_jti: pair.refresh_jti.clone(),
                previous_refresh_jti: None,
                last_seen_at: clock.now_unlocked(WaitBound::NoLock)?.timestamp(),
                refresh_expires_at: pair.refresh_expires_at,
                revoked: false,
                client: ClientContext::default(),
            }),
        )),
        clock,
    });
    // Credentials are publishable only after the product's session creation has committed.
    let authenticated = verifier.verify(&pair.access_token, AuthTokenType::Access)?;
    {
        let state = store.state.lock().map_err(|_| AuthError::InvalidPolicy)?;
        assert_eq!(authenticated.claims().session_version, state.0);
    }
    let coordinator = RefreshCoordinator::default();
    let service = RefreshTokenService::new(
        signer,
        verifier,
        store.clone(),
        RefreshPolicy::Strict,
        coordinator.clone(),
    );
    assert!(matches!(
        service
            .refresh(&pair.refresh_token, ClientContext::default(), lifetimes)
            .await?,
        RefreshOutcome::Rotated(_)
    ));
    assert_eq!(
        service
            .refresh(&pair.refresh_token, ClientContext::default(), lifetimes)
            .await?,
        RefreshOutcome::Rejected(RefreshRejection::ReuseDetected)
    );
    assert!(
        store
            .state
            .lock()
            .map_err(|_| AuthError::InvalidPolicy)?
            .1
            .is_none()
    );
    coordinator.close();
    assert_eq!(coordinator.active_requests(), 0);
    Ok(())
}
