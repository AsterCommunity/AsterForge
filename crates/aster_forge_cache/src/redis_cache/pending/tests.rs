use super::{PENDING_DELETES_CAP, PendingDeletes};

fn key(name: &str) -> (Vec<u8>, Vec<u8>) {
    (name.as_bytes().to_vec(), b"root".to_vec())
}

#[test]
fn a_settled_snapshot_forgets_what_it_deleted() {
    let pending = PendingDeletes::default();
    assert!(pending.is_empty());
    assert!(!pending.record(vec![key("a"), key("b")]));
    let snapshot = pending.snapshot();
    assert_eq!(snapshot.keys().count(), 2);
    assert!(pending.settle(&snapshot));
    assert!(pending.is_empty());
}

/// A key recorded again after the snapshot was taken may have been deleted after the flush's
/// `DEL`: settling the older snapshot keeps it.
#[test]
fn a_key_recorded_again_after_the_snapshot_stays() {
    let pending = PendingDeletes::default();
    pending.record(vec![key("a"), key("b")]);
    let snapshot = pending.snapshot();
    pending.record(vec![key("a")]);
    assert!(!pending.settle(&snapshot));
    let left: Vec<Vec<u8>> = pending.snapshot().keys().map(<[u8]>::to_vec).collect();
    assert_eq!(left, [b"a".to_vec()]);
}

/// Up to the cap the keys are kept as they are; one past it they collapse into their roots,
/// and the roots alone are kept.
#[test]
fn past_the_cap_keys_collapse_into_their_roots() {
    let pending = PendingDeletes::default();
    let keys = (0..PENDING_DELETES_CAP)
        .map(|index| {
            let root = if index % 2 == 0 { "root-a" } else { "root-b" };
            (
                format!("key-{index}").into_bytes(),
                root.as_bytes().to_vec(),
            )
        })
        .collect();
    assert!(!pending.record(keys));
    assert_eq!(pending.snapshot().keys().count(), PENDING_DELETES_CAP);
    assert!(pending.record(vec![(b"one-more".to_vec(), b"root-c".to_vec())]));
    let mut kept: Vec<Vec<u8>> = pending.snapshot().keys().map(<[u8]>::to_vec).collect();
    kept.sort();
    assert_eq!(
        kept,
        [b"root-a".to_vec(), b"root-b".to_vec(), b"root-c".to_vec()]
    );
    let snapshot = pending.snapshot();
    assert!(pending.settle(&snapshot));
}
