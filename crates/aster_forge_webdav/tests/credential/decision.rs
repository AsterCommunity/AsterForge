//! The whole-set lock decision, as tables over the operation, the lock and the principal's own lock.
//!
//! The hierarchy here is made of numbers, as a product that identifies resources by id would use.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_webdav::{
    ports::backend::{DavLockRefusal, DavLockScope},
    ports::credential::DavLockFacts,
    wire::headers::DavTreeDepth,
};

use super::*;

const A: &[u32] = &[1];
const A_X: &[u32] = &[1, 2];
const A_X_Y: &[u32] = &[1, 2, 3];
const TOP: &[u32] = &[];

const OWN: &str = "urn:uuid:own";
const OTHER: &str = "urn:uuid:other";

fn not_submitted(lock_root: &str, checked: &str) -> DavLockRefusal {
    DavLockRefusal::TokenNotSubmitted {
        lock_root: path(lock_root),
        checked: Some(path(checked)),
    }
}

/// A lock's root and its depth.
type Root = (&'static [u32], DavTreeDepth);

const ZERO: DavTreeDepth = DavTreeDepth::Zero;
const INF: DavTreeDepth = DavTreeDepth::Infinity;
const SHARED: DavLockScope = DavLockScope::Shared;
const EXCLUSIVE: DavLockScope = DavLockScope::Exclusive;

/// Alice's credentials, with both tokens submitted.
fn alice() -> DavMutationCredentials {
    let if_header = format!("(<{OWN}>) (<{OTHER}>) (Not <DAV:no-lock>)");
    let request = request(DavMethod::Put, "/", Some(&if_header));
    credentials(&Locks::default(), &request, principal(ALICE)).expect("If is true")
}

fn facts<'a>(
    (root, depth): Root,
    scope: DavLockScope,
    token: &'a str,
    creator: Option<&'a DavPrincipalId>,
) -> DavLockFacts<'a, u32> {
    DavLockFacts {
        root,
        depth,
        scope,
        token,
        creator,
        timeout_at: None,
    }
}

const SHARED_CASES: &[(&str, Root, Root, Root, bool)] = &[
    // (case, operation, Bob's lock, Alice's lock, allowed)
    ("same file", (A_X, ZERO), (A_X, ZERO), (A_X, ZERO), true),
    (
        "both depth 0, deep operation",
        (A, INF),
        (A, ZERO),
        (A, ZERO),
        true,
    ),
    (
        "same deep root, deep operation",
        (A, INF),
        (A, INF),
        (A, INF),
        true,
    ),
    // DELETE /a/: Alice's depth-0 lock does not protect /a/x, Bob's lock does.
    (
        "depth 0 against infinity, deep operation",
        (A, INF),
        (A, INF),
        (A, ZERO),
        false,
    ),
    // PROPPATCH /a/ changes the collection alone, which both locks protect.
    (
        "depth 0 against infinity, shallow operation",
        (A, ZERO),
        (A, INF),
        (A, ZERO),
        true,
    ),
    (
        "infinity against depth 0, deep operation",
        (A, INF),
        (A, ZERO),
        (A, INF),
        true,
    ),
    // PUT /a/x: one lock on the collection, one on the file, in either role.
    (
        "ancestor clears member",
        (A_X, ZERO),
        (A_X, ZERO),
        (A, INF),
        true,
    ),
    (
        "member clears ancestor",
        (A_X, ZERO),
        (A, INF),
        (A_X, ZERO),
        true,
    ),
    (
        "top clears member",
        (A_X, ZERO),
        (A_X, ZERO),
        (TOP, INF),
        true,
    ),
    // A depth-0 lock on the collection says nothing about the file.
    (
        "depth 0 ancestor",
        (A_X, ZERO),
        (A_X, ZERO),
        (A, ZERO),
        false,
    ),
    // DELETE /a/ with a lock below it.
    (
        "deep ancestor clears a lock below the target",
        (A, INF),
        (A_X, INF),
        (A, INF),
        true,
    ),
    (
        "same member lock below the target",
        (A, INF),
        (A_X, ZERO),
        (A_X, ZERO),
        true,
    ),
    (
        "a lock below does not clear its ancestor",
        (A, INF),
        (A, INF),
        (A_X, INF),
        false,
    ),
    (
        "a deeper lock does not clear its parent",
        (A, INF),
        (A_X, ZERO),
        (A_X_Y, INF),
        false,
    ),
    // Documented as conservative: a lock does not say whether its root is a collection.
    (
        "depth 0 against infinity on a member",
        (A, INF),
        (A_X, INF),
        (A_X, ZERO),
        false,
    ),
    // The backend reports a lock that is unrelated by name: its whole scope counts.
    (
        "unrelated root, same lock root",
        (A, ZERO),
        (A_X, ZERO),
        (A_X, ZERO),
        true,
    ),
    (
        "unrelated root, target lock",
        (A, ZERO),
        (A_X, ZERO),
        (A, ZERO),
        false,
    ),
];

/// RFC 4918 §6.2 and §7.4. Bob's shared lock is cleared exactly when Alice's shared lock protects
/// everything that Bob's protects within the operation.
#[test]
fn rfc4918_6_2_a_shared_lock_clears_what_it_protects() {
    let (alice_id, bob_id) = (id(ALICE), id(BOB));
    let credentials = alice();
    for &(case, (target, depth), bob, own, allowed) in SHARED_CASES {
        let bob = facts(bob, SHARED, "urn:uuid:bob", Some(&bob_id));
        let own = facts(own, SHARED, OWN, Some(&alice_id));
        for locks in [[bob, own], [own, bob]] {
            let blocking = credentials.blocking_lock(target, depth, &locks, NOW);
            assert_eq!(blocking.is_none(), allowed, "{case}");
            if let Some(blocking) = blocking {
                assert_eq!(locks[blocking.index()], bob, "{case}");
                assert_eq!(
                    blocking.refusal(&path("/a/"), &path("/a/x")),
                    not_submitted("/a/", "/a/x")
                );
            }
        }
    }
}

/// What Alice's own satisfied shared lock on the same resource does not clear.
#[test]
fn only_shared_webdav_locks_are_cleared_by_another_lock() {
    let (alice_id, bob_id) = (id(ALICE), id(BOB));
    let credentials = alice();
    let root: Root = (A, INF);
    let own = facts(root, SHARED, OWN, Some(&alice_id));
    for (scope, creator, allowed) in [
        (SHARED, Some(&bob_id), true),
        (EXCLUSIVE, Some(&bob_id), false),
        (SHARED, None, false),
        (EXCLUSIVE, None, false),
        // Alice's second lock: its token was submitted, so it is satisfied by itself.
        (SHARED, Some(&alice_id), true),
        (EXCLUSIVE, Some(&alice_id), true),
    ] {
        let other = facts(root, scope, OTHER, creator);
        for depth in [ZERO, INF] {
            let blocking = credentials.blocking_lock(A, depth, &[own, other], NOW);
            assert_eq!(
                blocking.map(|blocking| (
                    blocking.index(),
                    blocking.refusal(&path("/a/"), &path("/a/"))
                )),
                (!allowed).then(|| (
                    1,
                    DavLockRefusal::NotUsable {
                        lock_root: path("/a/"),
                        checked: Some(path("/a/")),
                    }
                )),
                "{scope:?}, creator {creator:?}"
            );
        }
    }
}

/// Alice's own lock helps only if it is shared, hers, submitted and not expired.
#[test]
fn only_a_satisfied_shared_lock_clears_another() {
    let (alice_id, bob_id) = (id(ALICE), id(BOB));
    let credentials = alice();
    let root: Root = (A, INF);
    let bob = facts(root, SHARED, "urn:uuid:bob", Some(&bob_id));
    let own = facts(root, SHARED, OWN, Some(&alice_id));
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
                scope: EXCLUSIVE,
                ..own
            },
            false,
        ),
    ] {
        assert_eq!(
            credentials
                .blocking_lock(A, INF, &[bob, own], NOW)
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
                .blocking_lock(A, INF, &[bob, own], NOW)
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
            scope: DavLockScope::Shared,
            ..lock("/locked/", "urn:uuid:bob", Some(BOB))
        },
        DavLock {
            scope: DavLockScope::Shared,
            ..lock("/locked", TOKEN, Some(ALICE))
        },
    ]);
    let if_header = format!("(<{TOKEN}>)");
    let request = request(DavMethod::Delete, "/locked/", Some(&if_header));
    let credentials = credentials(&locks, &request, principal(ALICE)).expect("If is true");
    assert_eq!(
        block_on(enforce_unlocked(
            &locks,
            &on(request.target()),
            INF,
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
    let own = |root| facts(root, SHARED, OWN, Some(&alice_id));
    let bob = |root| facts(root, SHARED, "urn:uuid:bob", Some(&bob_id));

    let one_left = [own((A_X, INF)), bob((A_X, ZERO)), bob((A, ZERO))];
    let blocking = credentials.blocking_lock(A, INF, &one_left, NOW);
    assert_eq!(
        blocking.map(|blocking| (
            blocking.index(),
            blocking.refusal(&path("/a/"), &path("/a/"))
        )),
        Some((2, not_submitted("/a/", "/a/")))
    );
    let together = [own((A, ZERO)), own((A_X, INF)), bob((A, INF))];
    assert!(credentials.blocking_lock(A, INF, &together, NOW).is_some());
}
