//! LOCK and UNLOCK when the lock port or the backend refuses: each refusal answers by its kind.

use super::*;

/// The port's own failure, in its transaction, is answered by its kind.
#[test]
fn a_failure_of_the_lock_port_is_answered_by_its_kind() {
    for (error, status) in [
        (
            DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal)),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            DavBackendError::new(DavBackendErrorKind::Forbidden).into(),
            StatusCode::FORBIDDEN,
        ),
        (DavLockError::ParentMissing, StatusCode::CONFLICT),
    ] {
        let mut memory = Memory::new(&[], &["/a.txt"]);
        memory.lock_failure = Some(error.clone());
        let response = send_lock(&memory, alice(), "/a.txt", &[], &lockinfo("exclusive"));
        assert_eq!(response.status, status, "{error:?}");
        assert_eq!(memory.calls().len(), 1, "{error:?}");
    }
    // One representation of a refusal, and one of a lock-store limit.
    assert_eq!(
        DavLockError::from(DavBackendError::new(DavBackendErrorKind::Forbidden)),
        DavLockError::Forbidden
    );
    assert_eq!(
        DavLockError::from(DavBackendError::new(DavBackendErrorKind::StorageLimit)),
        DavLockError::LimitExceeded
    );
}

/// RFC 4918 §11.5: 507 when "the server is unable to store the representation needed to
/// successfully complete the request"; Forge answers a backend's lock limit with it.
#[test]
fn rfc4918_11_5_a_full_lock_store_is_507() {
    let mut memory = Memory::new(&[], &["/a.txt"]);
    memory.lock_limit = 0;
    let response = send_lock(&memory, alice(), "/a.txt", &[], &lockinfo("exclusive"));

    assert_eq!(response.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_not_cached(&response);
}

/// A backend failure is answered by its kind, the same way for LOCK and UNLOCK.
#[test]
fn a_backend_failure_is_answered_by_its_kind() {
    for (kind, status) in [
        (DavBackendErrorKind::Forbidden, StatusCode::FORBIDDEN),
        (
            DavBackendErrorKind::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let mut memory = Memory::new(&[], &["/a.txt"]);
        memory.hold(held(
            "urn:uuid:alice",
            "/a.txt",
            "alice",
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
        ));
        memory.failure = Some(kind);
        let locked = send_lock(&memory, alice(), "/a.txt", &[], &lockinfo("exclusive"));
        assert_eq!(locked.status, status, "LOCK {kind:?}");
        assert_not_cached(&locked);
        let unlocked = send_unlock(
            &memory,
            alice(),
            "/a.txt",
            &[("Lock-Token", "<urn:uuid:alice>")],
        );
        assert_eq!(unlocked.status, status, "UNLOCK {kind:?}");
        assert_not_cached(&unlocked);
    }
}

/// [RFC 4918 §11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5): a lock port that
/// refuses in its transaction on a server limit that is neither quota nor disk (a lock-metadata
/// budget) answers LOCK with a plain 507 and no precondition body. UNLOCK answers a backend's
/// storage limit on any of its ports the same way.
#[test]
fn rfc4918_11_5_a_lock_over_a_storage_limit_is_a_plain_507() {
    let mut memory = Memory::new(&[], &["/a.txt"]);
    memory.lock_failure = Some(DavBackendError::new(DavBackendErrorKind::StorageLimit).into());
    let locked = send_lock(&memory, alice(), "/a.txt", &[], &lockinfo("exclusive"));
    assert_eq!(locked.status, StatusCode::INSUFFICIENT_STORAGE);
    assert!(
        matches!(locked.body, DavResponseBody::Empty),
        "{}",
        body(&locked)
    );
    assert_eq!(memory.calls().len(), 1, "the lock port ran and refused");

    let mut memory = Memory::new(&[], &["/a.txt"]);
    memory.hold(held(
        "urn:uuid:alice",
        "/a.txt",
        "alice",
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
    ));
    memory.failure = Some(DavBackendErrorKind::StorageLimit);
    let unlocked = send_unlock(
        &memory,
        alice(),
        "/a.txt",
        &[("Lock-Token", "<urn:uuid:alice>")],
    );
    assert_eq!(unlocked.status, StatusCode::INSUFFICIENT_STORAGE);
    assert!(matches!(unlocked.body, DavResponseBody::Empty));
}
