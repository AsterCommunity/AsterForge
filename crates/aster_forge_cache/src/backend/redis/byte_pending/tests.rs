use super::{BYTE_PENDING_DELETES_CAP, BytePendingDeletes};

fn key(name: &str) -> Vec<u8> {
    format!("byte:{name}").into_bytes()
}

#[test]
fn records_keys_and_reports_containment() {
    let pending = BytePendingDeletes::default();
    assert!(pending.snapshot().is_empty());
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
fn past_the_cap_some_batch_key_is_evicted_and_the_loss_is_visible() {
    let pending = BytePendingDeletes::default();
    let keys: Vec<Vec<u8>> = (0..BYTE_PENDING_DELETES_CAP)
        .map(|index| key(&index.to_string()))
        .collect();
    // One batch shares one sequence, so the victim among the batch is whichever the set holds
    // first; what the contract pins is the bound and the visibility, not the victim.
    pending.record(&keys);
    assert_eq!(
        pending.record(&[key("newest")]),
        super::Recorded::Evicted(1)
    );
    assert!(pending.contains(&key("newest")));
    assert_eq!(pending.snapshot().keys().count(), BYTE_PENDING_DELETES_CAP);
    let batch_survivors = (0..BYTE_PENDING_DELETES_CAP)
        .filter(|index| pending.contains(&key(&index.to_string())))
        .count();
    assert_eq!(
        batch_survivors,
        BYTE_PENDING_DELETES_CAP - 1,
        "exactly one batch key was evicted"
    );
}

/// A batch that pushes several keys past the bound reports every eviction, not just one.
#[test]
fn a_batch_evicts_and_counts_every_key_past_the_cap() {
    let pending = BytePendingDeletes::default();
    let keys: Vec<Vec<u8>> = (0..BYTE_PENDING_DELETES_CAP)
        .map(|index| key(&index.to_string()))
        .collect();
    pending.record(&keys);
    let extra: Vec<Vec<u8>> = (0..5).map(|index| key(&format!("extra:{index}"))).collect();
    assert_eq!(pending.record(&extra), super::Recorded::Evicted(5));
    assert_eq!(pending.snapshot().keys().count(), BYTE_PENDING_DELETES_CAP);
    for index in 0..5 {
        assert!(pending.contains(&key(&format!("extra:{index}"))));
    }
    let batch_survivors = (0..BYTE_PENDING_DELETES_CAP)
        .filter(|index| pending.contains(&key(&index.to_string())))
        .count();
    assert_eq!(batch_survivors, BYTE_PENDING_DELETES_CAP - 5);
}

#[test]
fn a_rerecorded_key_is_not_the_oldest_even_when_first() {
    let pending = BytePendingDeletes::default();
    let keys: Vec<Vec<u8>> = (0..BYTE_PENDING_DELETES_CAP)
        .map(|index| key(&index.to_string()))
        .collect();
    pending.record(&keys);
    // Re-recording "0" bumps its sequence above the batch's shared one, so the eviction takes
    // a batch key instead, and "0" survives alongside "newest".
    pending.record(&[key("0")]);
    assert_eq!(
        pending.record(&[key("newest")]),
        super::Recorded::Evicted(1)
    );
    assert!(pending.contains(&key("0")));
    assert!(pending.contains(&key("newest")));
    assert_eq!(pending.snapshot().keys().count(), BYTE_PENDING_DELETES_CAP);
    assert!(
        (1..BYTE_PENDING_DELETES_CAP).any(|index| !pending.contains(&key(&index.to_string()))),
        "a batch key was the eviction victim"
    );
}

#[test]
fn cancellation_only_covers_deletes_recorded_at_or_before_the_write_started() {
    let pending = BytePendingDeletes::default();
    pending.record(&[key("older")]);
    let started = pending.sequence();
    pending.record(&[key("during")]);
    pending.remove_recorded_up_to(&key("older"), started);
    pending.remove_recorded_up_to(&key("during"), started);
    assert!(
        !pending.contains(&key("older")),
        "recorded before the write"
    );
    assert!(
        pending.contains(&key("during")),
        "recorded while the write was in flight"
    );
}
