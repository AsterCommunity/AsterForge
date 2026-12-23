use super::{BYTE_PENDING_DELETES_CAP, BytePendingDeletes, FailureRun};

fn key(name: &str) -> Vec<u8> {
    format!("byte:{name}").into_bytes()
}

#[test]
fn records_keys_and_reports_containment() {
    let pending = BytePendingDeletes::default();
    assert!(pending.snapshot().is_none());
    assert_eq!(pending.record(&[key("a"), key("b")]), super::Recorded::Kept);
    assert!(pending.contains(&key("a")));
    assert!(pending.contains(&key("b")));
    assert!(!pending.contains(&key("c")));
}

#[tokio::test]
async fn writers_exclude_only_their_keys_and_release_them_on_drop() {
    let pending = BytePendingDeletes::default();
    pending.record(&[b"a", b"b"]);
    let first = pending.begin_write(b"a").await;
    let second = pending.begin_write(b"a").await;
    let replay = pending.snapshot().unwrap();
    assert_eq!(replay.keys().collect::<Vec<_>>(), [b"b".as_slice()]);
    assert!(pending.snapshot().is_none(), "one active batch");
    replay.settle();
    drop(first);
    assert!(pending.snapshot().is_none(), "second writer still holds a");
    drop(second);
    let retry = pending.snapshot().unwrap();
    assert_eq!(retry.keys().collect::<Vec<_>>(), [b"a".as_slice()]);
    retry.settle();
    assert!(pending.snapshot().is_none());
}

#[tokio::test]
async fn eviction_cannot_hide_an_already_dispatched_delete_from_a_writer() {
    let pending = BytePendingDeletes::default();
    pending.record(&[b"old"]);
    let replay = pending.snapshot().unwrap();
    let more: Vec<_> = (0..BYTE_PENDING_DELETES_CAP)
        .map(|n| key(&n.to_string()))
        .collect();
    assert_eq!(
        pending.record(&more),
        super::Recorded::Evicted(1, FailureRun::Started)
    );
    assert!(!pending.contains(b"old"));
    let mut writer = std::pin::pin!(pending.begin_write(b"old"));
    assert!(
        futures::poll!(&mut writer).is_pending(),
        "an eviction cannot recall DEL"
    );
    replay.settle();
    assert!(writer.await.is_none());
    assert_eq!(
        pending.snapshot().unwrap().keys().count(),
        BYTE_PENDING_DELETES_CAP
    );
}

#[test]
fn settle_removes_snapshot_matches_and_keeps_rerecorded_keys() {
    let pending = BytePendingDeletes::default();
    pending.record(&[key("a")]);
    let snapshot = pending.snapshot().unwrap();
    // The same key recorded again after the snapshot: its newer delete may have run after the
    // flushed `DEL`, so the snapshot does not settle it.
    pending.record(&[key("a")]);
    pending.record(&[key("b")]);
    snapshot.settle();
    assert!(pending.contains(&key("a")));
    assert!(pending.contains(&key("b")));

    // A snapshot of the current state settles: the `DEL` ran after the latest record.
    let fresh = pending.snapshot().unwrap();
    fresh.settle();
    assert!(!pending.contains(&key("a")));
    assert!(!pending.contains(&key("b")));
}

#[test]
fn a_large_batch_does_not_leave_an_input_sized_pending_table() {
    let pending = BytePendingDeletes::default();
    let keys: Vec<_> = (0..BYTE_PENDING_DELETES_CAP * 4)
        .map(usize::to_be_bytes)
        .collect();
    assert_eq!(
        pending.record(&keys),
        super::Recorded::Evicted(3 * BYTE_PENDING_DELETES_CAP, FailureRun::Started)
    );
    let state = pending.state();
    assert_eq!(state.keys.len(), BYTE_PENDING_DELETES_CAP);
    assert!(
        state.keys.capacity() < keys.len(),
        "the table grew to the input size"
    );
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
        super::Recorded::Evicted(1, FailureRun::Started)
    );
    assert!(pending.contains(&key("newest")));
    assert_eq!(
        pending.snapshot().unwrap().keys().count(),
        BYTE_PENDING_DELETES_CAP
    );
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
    assert_eq!(
        pending.record(&extra),
        super::Recorded::Evicted(5, FailureRun::Started)
    );
    assert_eq!(
        pending.snapshot().unwrap().keys().count(),
        BYTE_PENDING_DELETES_CAP
    );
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
        super::Recorded::Evicted(1, FailureRun::Started)
    );
    assert!(pending.contains(&key("0")));
    assert!(pending.contains(&key("newest")));
    assert_eq!(
        pending.snapshot().unwrap().keys().count(),
        BYTE_PENDING_DELETES_CAP
    );
    assert!(
        (1..BYTE_PENDING_DELETES_CAP).any(|index| !pending.contains(&key(&index.to_string()))),
        "a batch key was the eviction victim"
    );
}

#[tokio::test]
async fn a_write_cancels_only_its_own_generation() {
    let pending = BytePendingDeletes::default();
    pending.record(&[key("older"), key("during")]);
    let older = pending.begin_write(&key("older")).await;
    let during = pending.begin_write(&key("during")).await;
    pending.record(&[key("during")]);
    pending.written(&key("older"), older);
    pending.written(&key("during"), during);
    assert!(
        !pending.contains(&key("older")),
        "recorded before the write"
    );
    assert!(
        pending.contains(&key("during")),
        "re-recorded during the write"
    );
}
