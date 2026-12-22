//! A product tests its own lock port without a request: `testing` builds the values Forge hands
//! the port while it runs one (feature `test-support`).

use aster_forge_utils::http_validators::Existence;
use std::time::Duration;

use aster_forge_webdav::{
    path::DavPath,
    ports::backend::{DavBackendErrorKind, DavLockError, DavLockScope, DavLockSystem},
    ports::credential::{DavPrincipal, DavPrincipalId},
    testing,
    wire::headers::DavTreeDepth,
};
use futures::executor::block_on;

#[path = "support/memory.rs"]
#[expect(
    dead_code,
    reason = "the shared backend records calls that only the protocol suites read"
)]
mod memory;

use memory::{Memory, PathTarget};

fn alice() -> DavPrincipal {
    DavPrincipal::Authenticated(DavPrincipalId::new("alice").expect("principal id"))
}

fn target(path: &str) -> PathTarget {
    PathTarget(DavPath::new(path).expect("path"))
}

/// The three lock-port calls, each from a value `testing` built.
#[test]
fn a_lock_port_is_tested_with_the_testing_constructors() {
    let memory = Memory::new(&[], &["/a.txt"]);
    let target = target("/a.txt");
    let credentials = testing::mutation_credentials(alice(), []);
    let request = testing::lock_acquire_request(
        &target,
        None,
        Duration::from_mins(1),
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        &credentials,
    )
    .expect("alice may hold a lock");
    let acquired = block_on(memory.lock(request)).expect("the lock");
    assert_eq!(acquired.resource_before, Existence::Exists);
    let token = acquired.lock.token;

    let refreshed = block_on(memory.refresh(testing::lock_renewal(
        &target,
        &token,
        Duration::from_mins(2),
    )))
    .expect("the refresh");
    assert_eq!(
        refreshed.timeout_at,
        Some(memory::NOW + Duration::from_mins(2))
    );

    block_on(memory.unlock(testing::lock_removal(&target, &token))).expect("the removal");
    assert_eq!(memory.locks().len(), 0);
}

/// RFC 4918 §6.4: no lock without a creator, in a test either.
#[test]
fn an_anonymous_principal_gets_no_acquisition() {
    let target = target("/a.txt");
    let credentials = testing::mutation_credentials(DavPrincipal::Anonymous, []);
    assert!(
        testing::lock_acquire_request(
            &target,
            None,
            Duration::from_mins(1),
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
            &credentials,
        )
        .is_none()
    );
}

/// A backend that re-checks expiry in its refresh transaction refuses with `TokenMismatch` and
/// leaves the expired lock where it was: `timeout_at == now` is already expired (RFC 4918 §6.6).
#[test]
fn the_expired_refresh_check_passes_for_a_compliant_backend() {
    let memory = Memory::new(&[], &["/a.txt"]);
    let mut expired = memory::held(
        "urn:uuid:expired",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    );
    expired.timeout_at = Some(memory::NOW);
    memory.hold(expired);
    let target = target("/a.txt");

    block_on(testing::assert_refresh_refuses_expired_lock(
        &memory,
        &target,
        "urn:uuid:expired",
        Duration::from_mins(1),
    ));

    assert!(
        memory
            .locks()
            .iter()
            .all(|lock| lock.timeout_at == Some(memory::NOW)),
        "the refused refresh must not extend the lock"
    );
}

/// The reference product backend's bug: refreshing an expired lock without re-checking expiry
/// lets it come back, and the check fails on that backend.
#[test]
#[should_panic(expected = "an expired lock must not be refreshed: expected TokenMismatch")]
fn the_expired_refresh_check_rejects_a_backend_that_revives_the_lock() {
    let mut memory = Memory::new(&[], &["/a.txt"]);
    memory.refresh_rechecks_lock = false;
    let mut expired = memory::held(
        "urn:uuid:expired",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    );
    expired.timeout_at = Some(memory::NOW);
    memory.hold(expired);
    let target = target("/a.txt");

    block_on(testing::assert_refresh_refuses_expired_lock(
        &memory,
        &target,
        "urn:uuid:expired",
        Duration::from_mins(1),
    ));
}

/// The contract asks for `TokenMismatch` itself; a backend error does not satisfy the check.
#[test]
#[should_panic(expected = "expected TokenMismatch")]
fn the_expired_refresh_check_rejects_another_failure() {
    let mut memory = Memory::new(&[], &["/a.txt"]);
    memory.failure = Some(DavBackendErrorKind::Internal);
    let mut expired = memory::held(
        "urn:uuid:expired",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    );
    expired.timeout_at = Some(memory::NOW);
    memory.hold(expired);
    let target = target("/a.txt");

    block_on(testing::assert_refresh_refuses_expired_lock(
        &memory,
        &target,
        "urn:uuid:expired",
        Duration::from_mins(1),
    ));
}

/// Credentials carry the tokens a test names, so a port's parent check can be exercised.
#[test]
fn credentials_carry_the_named_tokens() {
    let memory = Memory::new(&["/docs"], &[]);
    memory.hold(memory::held(
        "urn:uuid:parent",
        "/docs/",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    let target = target("/docs/new.txt");
    for (tokens, granted) in [(vec![], false), (vec!["urn:uuid:parent".to_owned()], true)] {
        let credentials = testing::mutation_credentials(alice(), tokens);
        let request = testing::lock_acquire_request(
            &target,
            None,
            Duration::from_mins(1),
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
            &credentials,
        )
        .expect("alice may hold a lock");
        let result = block_on(memory.lock(request));
        assert_eq!(
            result.is_ok(),
            granted,
            "{:?}",
            result.as_ref().err().map(DavLockError::to_string)
        );
    }
}
