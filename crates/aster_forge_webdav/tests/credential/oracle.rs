//! The lock decision against an oracle that asks RFC 4918 about every resource on its own.
//!
//! All combinations of one and two locks, and of three shared or exclusive locks that are either
//! Alice's with a submitted token or Bob's, over a small tree.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use aster_forge_webdav::ports::credential::DavLockFacts;

use super::*;

const ROOTS: [&[u8]; 5] = [&[], &[1], &[1, 2], &[1, 2, 3], &[1, 4]];
/// A lock does not say whether its root has members, so every root may have one that nobody saw.
const UNSEEN: u8 = 9;

const SUBMITTED: &str = "urn:uuid:submitted";
const MISSING: &str = "urn:uuid:missing";

type Facts<'a> = DavLockFacts<'a, u8>;

fn protects(lock: &Facts<'_>, resource: &[u8]) -> bool {
    resource == lock.root
        || (lock.depth == DavTreeDepth::Infinity && resource.starts_with(lock.root))
}

/// Alice submits [`SUBMITTED`] and nothing else.
fn satisfied(lock: &Facts<'_>) -> bool {
    lock.token == SUBMITTED && lock.creator.is_some_and(|id| id.as_str() == ALICE)
}

/// Whether some resource the operation changes is locked against Alice.
fn is_blocked(changed: &[Vec<u8>], locks: &[Facts<'_>]) -> bool {
    changed.iter().any(|resource| {
        let on_it = || locks.iter().filter(move |lock| protects(lock, resource));
        // §6.4, and a lock that no WebDAV principal created. §7.5: exclusive locks need their token.
        on_it().any(|lock| lock.creator.is_none() || (lock.scope == DavLockScope::Exclusive && !satisfied(lock)))
            // §6.2: among shared locks, a valid one of her own is enough.
            || (on_it().any(|lock| !satisfied(lock))
                && !on_it().any(|lock| lock.scope == DavLockScope::Shared && satisfied(lock)))
    })
}

struct Operation {
    target: &'static [u8],
    depth: DavTreeDepth,
    /// Every resource the operation changes.
    changed: Vec<Vec<u8>>,
}

struct Comparison {
    credentials: DavMutationCredentials,
    operations: Vec<Operation>,
    compared: usize,
}

impl Comparison {
    fn new() -> Self {
        let resources = ROOTS
            .iter()
            .flat_map(|root| [root.to_vec(), [*root, &[UNSEEN]].concat()])
            .collect::<Vec<_>>();
        let operations = ROOTS
            .iter()
            .flat_map(|target| {
                [
                    (*target, DavTreeDepth::Zero),
                    (*target, DavTreeDepth::Infinity),
                ]
            })
            .map(|(target, depth)| {
                let changed = resources
                    .iter()
                    .filter(|resource| {
                        resource.as_slice() == target
                            || (depth == DavTreeDepth::Infinity && resource.starts_with(target))
                    })
                    .cloned()
                    .collect();
                Operation {
                    target,
                    depth,
                    changed,
                }
            })
            .collect();
        let request = request(
            DavMethod::Put,
            "/",
            Some(&format!("(<{SUBMITTED}>) (Not <DAV:no-lock>)")),
        );
        Self {
            credentials: credentials(&Locks::default(), &request, principal(ALICE))
                .expect("If is true"),
            operations,
            compared: 0,
        }
    }

    fn compare(&mut self, locks: &[Facts<'_>]) {
        for Operation {
            target,
            depth,
            changed,
        } in &self.operations
        {
            let relevant = locks
                .iter()
                .all(|lock| changed.iter().any(|resource| protects(lock, resource)));
            if !relevant {
                continue;
            }
            let refused = self
                .credentials
                .blocking_lock(target, *depth, locks, NOW)
                .is_some();
            let blocked = is_blocked(changed, locks);
            assert!(
                refused || !blocked,
                "wrongly allowed: {target:?}, {depth:?}, {locks:#?}"
            );
            // Only several own shared locks can cover another lock together.
            let own = locks
                .iter()
                .filter(|lock| lock.scope == DavLockScope::Shared && satisfied(lock))
                .count();
            assert!(
                !refused || blocked || own > 1,
                "wrongly refused: {target:?}, {depth:?}, {locks:#?}"
            );
            self.compared += 1;
        }
    }
}

#[test]
fn rfc4918_the_decision_agrees_with_a_check_of_every_resource() {
    let (alice, bob) = (id(ALICE), id(BOB));
    let mut locks = Vec::new();
    for root in ROOTS {
        for (depth, scope) in [
            (DavTreeDepth::Zero, DavLockScope::Exclusive),
            (DavTreeDepth::Zero, DavLockScope::Shared),
            (DavTreeDepth::Infinity, DavLockScope::Exclusive),
            (DavTreeDepth::Infinity, DavLockScope::Shared),
        ] {
            for (creator, token) in [
                (Some(&alice), SUBMITTED),
                (Some(&bob), MISSING),
                (Some(&alice), MISSING),
                (Some(&bob), SUBMITTED),
                (None, SUBMITTED),
            ] {
                locks.push(DavLockFacts {
                    root,
                    depth,
                    scope,
                    token,
                    creator,
                    timeout_at: None,
                });
            }
        }
    }
    // The first two of the five holders above.
    let plain = locks
        .chunks(5)
        .flat_map(|holders| &holders[..2])
        .copied()
        .collect::<Vec<_>>();

    let mut comparison = Comparison::new();
    for (index, first) in locks.iter().enumerate() {
        comparison.compare(&[*first]);
        for second in &locks[index + 1..] {
            comparison.compare(&[*first, *second]);
        }
    }
    for (index, first) in plain.iter().enumerate() {
        for (offset, second) in plain[index + 1..].iter().enumerate() {
            for third in &plain[index + offset + 2..] {
                comparison.compare(&[*first, *second, *third]);
            }
        }
    }
    assert_eq!(comparison.compared, 39_940);
}
