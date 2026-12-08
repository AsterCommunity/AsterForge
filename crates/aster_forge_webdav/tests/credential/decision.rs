//! The whole-set lock decision, as tables over the operation, the lock and the principal's own lock.
//!
//! The hierarchy here is made of numbers, as a product that identifies resources by id would use.

use aster_forge_webdav::{DavLockFacts, DavLockRefusal};

use super::*;

const A: &[u32] = &[1];
const A_X: &[u32] = &[1, 2];
const A_X_Y: &[u32] = &[1, 2, 3];
const TOP: &[u32] = &[];

const OWN: &str = "urn:uuid:own";
const OTHER: &str = "urn:uuid:other";

fn not_submitted(lock_root: &str) -> DavLockRefusal {
    DavLockRefusal::TokenNotSubmitted {
        lock_root: path(lock_root),
    }
}

/// A lock's root and whether it has depth infinity.
type Scope = (&'static [u32], bool);

/// Alice's credentials, with both tokens submitted.
fn alice() -> DavMutationCredentials {
    let if_header = format!("(<{OWN}>) (<{OTHER}>) (Not <DAV:no-lock>)");
    let request = request(DavMethod::Put, "/", Some(&if_header));
    credentials(&Locks::default(), &request, principal(ALICE)).expect("If is true")
}

fn facts<'a>(
    (root, deep): Scope,
    shared: bool,
    token: &'a str,
    creator: Option<&'a DavPrincipalId>,
) -> DavLockFacts<'a, u32> {
    DavLockFacts {
        root,
        deep,
        shared,
        token,
        creator,
        timeout_at: None,
    }
}

const SHARED_CASES: &[(&str, Scope, Scope, Scope, bool)] = &[
    // (case, operation, Bob's lock, Alice's lock, allowed)
    ("same file", (A_X, false), (A_X, false), (A_X, false), true),
    (
        "both depth 0, deep operation",
        (A, true),
        (A, false),
        (A, false),
        true,
    ),
    (
        "same deep root, deep operation",
        (A, true),
        (A, true),
        (A, true),
        true,
    ),
    // DELETE /a/: Alice's depth-0 lock does not protect /a/x, Bob's lock does.
    (
        "depth 0 against infinity, deep operation",
        (A, true),
        (A, true),
        (A, false),
        false,
    ),
    // PROPPATCH /a/ changes the collection alone, which both locks protect.
    (
        "depth 0 against infinity, shallow operation",
        (A, false),
        (A, true),
        (A, false),
        true,
    ),
    (
        "infinity against depth 0, deep operation",
        (A, true),
        (A, false),
        (A, true),
        true,
    ),
    // PUT /a/x: one lock on the collection, one on the file, in either role.
    (
        "ancestor clears member",
        (A_X, false),
        (A_X, false),
        (A, true),
        true,
    ),
    (
        "member clears ancestor",
        (A_X, false),
        (A, true),
        (A_X, false),
        true,
    ),
    (
        "top clears member",
        (A_X, false),
        (A_X, false),
        (TOP, true),
        true,
    ),
    // A depth-0 lock on the collection says nothing about the file.
    (
        "depth 0 ancestor",
        (A_X, false),
        (A_X, false),
        (A, false),
        false,
    ),
    // DELETE /a/ with a lock below it.
    (
        "deep ancestor clears a lock below the target",
        (A, true),
        (A_X, true),
        (A, true),
        true,
    ),
    (
        "same member lock below the target",
        (A, true),
        (A_X, false),
        (A_X, false),
        true,
    ),
    (
        "a lock below does not clear its ancestor",
        (A, true),
        (A, true),
        (A_X, true),
        false,
    ),
    (
        "a deeper lock does not clear its parent",
        (A, true),
        (A_X, false),
        (A_X_Y, true),
        false,
    ),
    // Documented as conservative: a lock does not say whether its root is a collection.
    (
        "depth 0 against infinity on a member",
        (A, true),
        (A_X, true),
        (A_X, false),
        false,
    ),
    // The backend reports a lock that is unrelated by name: its whole scope counts.
    (
        "unrelated root, same lock root",
        (A, false),
        (A_X, false),
        (A_X, false),
        true,
    ),
    (
        "unrelated root, target lock",
        (A, false),
        (A_X, false),
        (A, false),
        false,
    ),
];

/// RFC 4918 §6.2 and §7.4. Bob's shared lock is cleared exactly when Alice's shared lock protects
/// everything that Bob's protects within the operation.
#[test]
fn rfc4918_6_2_a_shared_lock_clears_what_it_protects() {
    let (alice_id, bob_id) = (id(ALICE), id(BOB));
    let credentials = alice();
    for &(case, (target, deep), bob, own, allowed) in SHARED_CASES {
        let bob = facts(bob, true, "urn:uuid:bob", Some(&bob_id));
        let own = facts(own, true, OWN, Some(&alice_id));
        for locks in [[bob, own], [own, bob]] {
            let blocking = credentials.blocking_lock(target, deep, &locks, NOW);
            assert_eq!(blocking.is_none(), allowed, "{case}");
            if let Some(blocking) = blocking {
                assert_eq!(locks[blocking.index()], bob, "{case}");
                assert_eq!(blocking.refusal(path("/a/")), not_submitted("/a/"));
            }
        }
    }
}

/// What Alice's own satisfied shared lock on the same resource does not clear.
#[test]
fn only_shared_webdav_locks_are_cleared_by_another_lock() {
    let (alice_id, bob_id) = (id(ALICE), id(BOB));
    let credentials = alice();
    let scope: Scope = (A, true);
    let own = facts(scope, true, OWN, Some(&alice_id));
    for (shared, creator, allowed) in [
        (true, Some(&bob_id), true),
        (false, Some(&bob_id), false),
        (true, None, false),
        (false, None, false),
        // Alice's second lock: its token was submitted, so it is satisfied by itself.
        (true, Some(&alice_id), true),
        (false, Some(&alice_id), true),
    ] {
        let other = facts(scope, shared, OTHER, creator);
        for deep in [false, true] {
            let blocking = credentials.blocking_lock(A, deep, &[own, other], NOW);
            assert_eq!(
                blocking.map(|blocking| (blocking.index(), blocking.refusal(path("/a/")))),
                (!allowed).then(|| (
                    1,
                    DavLockRefusal::NotUsable {
                        lock_root: path("/a/")
                    }
                )),
                "shared {shared}, creator {creator:?}"
            );
        }
    }
}

/// Alice's own lock helps only if it is shared, hers, submitted and not expired.
#[test]
fn only_a_satisfied_shared_lock_clears_another() {
    let (alice_id, bob_id) = (id(ALICE), id(BOB));
    let credentials = alice();
    let scope: Scope = (A, true);
    let bob = facts(scope, true, "urn:uuid:bob", Some(&bob_id));
    let own = facts(scope, true, OWN, Some(&alice_id));
    let expired = DavLockFacts {
        timeout_at: Some(NOW),
        ..own
    };
    let later = DavLockFacts {
        timeout_at: Some(NOW + Duration::from_nanos(1)),
        ..own
    };
    for (own, allowed) in [
        (own, true),
        (later, true),
        (expired, false),
        (
            DavLockFacts {
                shared: false,
                ..own
            },
            false,
        ),
    ] {
        assert_eq!(
            credentials
                .blocking_lock(A, true, &[bob, own], NOW)
                .is_none(),
            allowed,
            "{own:?}"
        );
    }
    for own in [
        DavLockFacts {
            token: "urn:uuid:not-submitted",
            ..own
        },
        DavLockFacts {
            creator: Some(&bob_id),
            ..own
        },
        DavLockFacts {
            creator: None,
            ..own
        },
    ] {
        assert!(
            credentials
                .blocking_lock(A, true, &[bob, own], NOW)
                .is_some(),
            "{own:?}"
        );
    }
}

/// `/a` and `/a/` name one resource, for the lock root comparison as for `DavLock::covers`.
#[test]
fn trailing_slashes_do_not_separate_lock_roots() {
    let locks = Locks::new(vec![
        DavLock {
            shared: true,
            ..lock("/locked/", "urn:uuid:bob", Some(BOB))
        },
        DavLock {
            shared: true,
            ..lock("/locked", TOKEN, Some(ALICE))
        },
    ]);
    let if_header = format!("(<{TOKEN}>)");
    let request = request(DavMethod::Delete, "/locked/", Some(&if_header));
    let credentials = credentials(&locks, &request, principal(ALICE)).expect("If is true");
    assert_eq!(
        block_on(enforce_unlocked(
            &locks,
            &request.target,
            true,
            &credentials
        )),
        Ok(())
    );
    assert_eq!(path("/").segments().count(), 0);
    assert!(path("/a/b/").segments().eq(["a", "b"]));
}

/// Each of another principal's locks needs to be cleared, and by one lock: several own locks that
/// cover it only together are documented as refused.
#[test]
fn every_lock_is_cleared_by_a_single_own_lock() {
    let (alice_id, bob_id) = (id(ALICE), id(BOB));
    let credentials = alice();
    let own = |scope| facts(scope, true, OWN, Some(&alice_id));
    let bob = |scope| facts(scope, true, "urn:uuid:bob", Some(&bob_id));

    let one_left = [own((A_X, true)), bob((A_X, false)), bob((A, false))];
    let blocking = credentials.blocking_lock(A, true, &one_left, NOW);
    assert_eq!(
        blocking.map(|blocking| (blocking.index(), blocking.refusal(path("/a/")))),
        Some((2, not_submitted("/a/")))
    );
    let together = [own((A, false)), own((A_X, true)), bob((A, true))];
    assert!(credentials.blocking_lock(A, true, &together, NOW).is_some());
}
