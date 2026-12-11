//! Rendering a stored lock as a `DAV:activelock`: the one path, [`active_lock`].

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::time::{Duration, SystemTime};

use aster_forge_xml::{BorrowedDocument, ElementRef};

use super::active_lock;
use crate::path::DavPath;
use crate::ports::backend::{DavLock, DavLockScope};
use crate::wire::headers::DavTreeDepth;
use crate::wire::xml::DavXmlFragment;
use crate::wire::xml::response::{dav_lock_discovery_element, dav_lock_response_element};

const NOW: SystemTime = SystemTime::UNIX_EPOCH;

fn lock(token: &str, root: &str, timeout_at: Option<SystemTime>) -> DavLock {
    DavLock {
        token: token.to_owned(),
        path: DavPath::new(root).expect("lock root"),
        creator: None,
        owner: None,
        timeout_at,
        scope: DavLockScope::Exclusive,
        depth: DavTreeDepth::Zero,
    }
}

fn discovery(locks: &[DavLock], now: SystemTime) -> String {
    let locks = locks
        .iter()
        .map(|lock| active_lock(lock, now, "/webdav"))
        .collect::<Vec<_>>();
    String::from_utf8(
        dav_lock_discovery_element(&locks)
            .to_bytes()
            .expect("lockdiscovery XML"),
    )
    .expect("UTF-8 lockdiscovery XML")
}

/// RFC 4918 §14.1 and §15.8: each `activelock` has its scope, type, depth, owner, timeout, token
/// and root, in that order, and the token and root are encoded hrefs.
#[test]
fn rfc4918_15_8_lockdiscovery_covers_owner_timeout_scope_depth_token_and_root() {
    let owner = DavXmlFragment::from_stored(
        "<Z:owner xmlns:Z=\"DAV:\"> <Z:href>用户 &amp; owner</Z:href>\n</Z:owner>".as_bytes(),
    )
    .expect("owner");
    let mut exclusive = lock("urn:uuid:a b", "/a b", Some(NOW + Duration::from_mins(2)));
    exclusive.owner = Some(owner.clone());
    exclusive.depth = DavTreeDepth::Infinity;
    let mut shared = lock("urn:uuid:shared", "/shared", None);
    shared.scope = DavLockScope::Shared;
    let output = discovery(&[exclusive.clone(), shared.clone()], NOW);
    assert!(output.contains("<D:exclusive"), "{output}");
    assert!(output.contains("<D:shared"), "{output}");
    assert!(output.contains("Second-120"), "{output}");
    assert!(output.contains("Infinite"), "{output}");
    assert!(output.contains("<D:depth>infinity</D:depth>"), "{output}");
    assert!(output.contains("urn:uuid:a%20b"), "{output}");
    assert!(output.contains("/webdav/a%20b"), "{output}");
    assert!(output.contains(owner.as_str()), "{output}");
    let parsed = BorrowedDocument::parse(output.as_bytes()).expect("lockdiscovery XML");
    let active_locks = parsed.root().child_elements().collect::<Vec<_>>();
    assert_eq!(active_locks.len(), 2);
    assert_eq!(
        active_locks[0]
            .child_elements()
            .map(ElementRef::name)
            .collect::<Vec<_>>(),
        [
            "lockscope",
            "locktype",
            "depth",
            "owner",
            "timeout",
            "locktoken",
            "lockroot",
        ]
    );
    assert_eq!(
        active_locks[1]
            .child_elements()
            .map(ElementRef::name)
            .collect::<Vec<_>>(),
        [
            "lockscope",
            "locktype",
            "depth",
            "timeout",
            "locktoken",
            "lockroot",
        ]
    );

    let response = String::from_utf8(
        dav_lock_response_element(&[active_lock(&exclusive, NOW, "/webdav")])
            .to_bytes()
            .expect("LOCK response XML"),
    )
    .expect("UTF-8");
    assert!(response.contains("xmlns:D=\"DAV:\""), "{response}");
    BorrowedDocument::parse(response.as_bytes()).expect("LOCK response XML");
}

/// RFC 4918 §14.29: `DAV:timeout` is "the number of seconds remaining before a lock expires",
/// from the stored expiry and the lock port's clock: zero once the expiry has passed, `Infinite`
/// without one.
#[test]
fn rfc4918_14_29_lockdiscovery_renders_the_seconds_remaining() {
    let hour = lock(
        "urn:uuid:lock",
        "/a.txt",
        Some(NOW + Duration::from_hours(1)),
    );
    let ten_minutes_in = discovery(std::slice::from_ref(&hour), NOW + Duration::from_mins(10));
    assert!(ten_minutes_in.contains("Second-3000"), "{ten_minutes_in}");
    let expired = discovery(std::slice::from_ref(&hour), NOW + Duration::from_hours(2));
    assert!(expired.contains("Second-0"), "{expired}");
    let infinite = discovery(&[lock("urn:uuid:lock", "/a.txt", None)], NOW);
    assert!(infinite.contains("Infinite"), "{infinite}");
}

/// RFC 4918 §10.7: `Second-N` "MUST NOT be greater than 2^32-1". The remaining time rounds up, so
/// a lock that still holds never reads as expired, and clamps at the limit whatever expiry the
/// product stored.
#[test]
fn rfc4918_10_7_second_n_rounds_up_and_never_exceeds_two_to_the_32_minus_1() {
    let almost_gone = lock(
        "urn:uuid:lock",
        "/a.txt",
        Some(NOW + Duration::from_millis(400)),
    );
    let output = discovery(std::slice::from_ref(&almost_gone), NOW);
    assert!(output.contains("Second-1<"), "{output}");
    let whole = lock(
        "urn:uuid:lock",
        "/a.txt",
        Some(NOW + Duration::from_secs(7)),
    );
    let output = discovery(std::slice::from_ref(&whole), NOW);
    assert!(output.contains("Second-7<"), "{output}");

    let limit = u64::from(u32::MAX);
    for stored in [limit, limit + 1, limit * 4] {
        let far = lock(
            "urn:uuid:lock",
            "/a.txt",
            Some(NOW + Duration::from_secs(stored)),
        );
        let output = discovery(std::slice::from_ref(&far), NOW);
        assert!(output.contains(&format!("Second-{limit}<")), "{output}");
    }
}
