use super::{BYTE_PENDING_DELETES_CAP, BytePendingDeletes};

fn key(name: &str) -> Vec<u8> {
    format!("byte:{name}").into_bytes()
}

#[test]
fn records_keys_and_reports_containment() {
    let pending = BytePendingDeletes::default();
    assert!(pending.is_empty());
    assert_eq!(pending.record(&[key("a"), key("b")]), super::Recorded::Kept);
    assert!(pending.contains(&key("a")));
    assert!(pending.contains(&key("b")));
    assert!(!pending.contains(&key("c")));
}

#[test]
fn settle_removes_snapshot_matches_and_keeps_rerecorded_keys() {
    let pending = BytePendingDeletes::default();
    pending.record(&[key("a")]);
    let snapshot = pending.snapshot();
    // The same key recorded again after the snapshot: its newer delete may have run after the
    // flushed `DEL`, so the snapshot does not settle it.
    pending.record(&[key("a")]);
    pending.record(&[key("b")]);
    pending.settle(&snapshot);
    assert!(pending.contains(&key("a")));
    assert!(pending.contains(&key("b")));

    // A snapshot of the current state settles: the `DEL` ran after the latest record.
    let fresh = pending.snapshot();
    pending.settle(&fresh);
    assert!(!pending.contains(&key("a")));
    assert!(!pending.contains(&key("b")));
}

#[test]
fn exactly_the_cap_is_kept() {
    let pending = BytePendingDeletes::default();
    let keys: Vec<Vec<u8>> = (0..BYTE_PENDING_DELETES_CAP)
        .map(|index| key(&index.to_string()))
        .collect();
    assert_eq!(pending.record(&keys), super::Recorded::Kept);
    assert!(pending.contains(&key("0")));
    assert!(pending.contains(&key(&(BYTE_PENDING_DELETES_CAP - 1).to_string())));
}

#[test]
fn past_the_cap_the_oldest_is_evicted_and_the_loss_is_visible() {
    let pending = BytePendingDeletes::default();
    let keys: Vec<Vec<u8>> = (0..BYTE_PENDING_DELETES_CAP)
        .map(|index| key(&index.to_string()))
        .collect();
    pending.record(&keys);
    assert_eq!(
        pending.record(&[key("newest")]),
        super::Recorded::EvictedOldest
    );
    // The first-recorded key had the lowest sequence and is gone; the newest is kept. The set
    // stays bounded at the cap.
    assert!(!pending.contains(&key("0")));
    assert!(pending.contains(&key("newest")));
    assert!(pending.contains(&key(&(BYTE_PENDING_DELETES_CAP - 1).to_string())));
    let fresh = pending.snapshot();
    assert_eq!(fresh.keys().count(), BYTE_PENDING_DELETES_CAP);
}

#[test]
fn a_rerecorded_key_is_not_the_oldest_even_when_first() {
    let pending = BytePendingDeletes::default();
    let keys: Vec<Vec<u8>> = (0..BYTE_PENDING_DELETES_CAP)
        .map(|index| key(&index.to_string()))
        .collect();
    pending.record(&keys);
    // Re-recording "0" bumps its sequence, so the eviction takes "1" instead.
    pending.record(&[key("0")]);
    assert_eq!(
        pending.record(&[key("newest")]),
        super::Recorded::EvictedOldest
    );
    assert!(pending.contains(&key("0")));
    assert!(!pending.contains(&key("1")));
    assert!(pending.contains(&key("newest")));
}
