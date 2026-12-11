//! `ContentReader`: chunked reads, read-ahead that starts on the second sequential read, one
//! budget for every buffered byte of every reader, cancelled read-ahead, the process-wide request
//! cap, failure recovery and one revision per reader. The throughput benchmark drives the Linux
//! engine (`aster_forge_cloud_files_linux`'s `read_ahead_contract`).
#![expect(
    clippy::arithmetic_side_effects,
    clippy::map_err_ignore,
    reason = "test code: a panic fails the test"
)]

use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use aster_forge_cloud_files_core::{
    BackendResult, CloudBackendError, CloudBackendErrorKind, CloudContentBackend,
    CloudFilesCoreError, CloudFilesLimits, CloudItemId, CloudItemKey, CloudNamespaceId,
    CloudRootId, CloudScope, ContentReadError, ContentReadRange, ContentReadRequest,
    ContentReadResponse, ContentReader, ContentRevision, MAX_READ_AHEAD_CHUNK_BYTES,
    MAX_READ_AHEAD_CHUNKS, ReadAhead, ReadAheadPolicy,
};
use async_trait::async_trait;
use bytes::Bytes;
use futures::future::BoxFuture;

const KIB: u64 = 1024;

fn key() -> CloudItemKey {
    CloudItemKey::new(
        CloudScope::new(
            CloudNamespaceId::new("namespace").unwrap(),
            CloudRootId::new("root").unwrap(),
        ),
        CloudItemId::new("item").unwrap(),
    )
}

fn revision(name: &str) -> ContentRevision {
    ContentRevision::from_slice(name.as_bytes()).unwrap()
}

/// The byte at `offset` of the test content: a pattern that tells every offset apart mod 251.
fn byte_at(offset: u64) -> u8 {
    u8::try_from(offset % 251).unwrap()
}

fn content(offset: u64, length: u64) -> Vec<u8> {
    (offset..offset + length).map(byte_at).collect()
}

/// How the backend answers, beside serving `revision` of a `size`-byte file.
#[derive(Default)]
struct Behaviour {
    /// Answers this many requests with a transient error first.
    fail_next: usize,
    /// Answers with bytes of another revision.
    wrong_revision: bool,
    /// Requests at this offset wait for a permit of this gate.
    gate: Option<(Arc<tokio::sync::Semaphore>, u64)>,
}

struct Backend {
    revision: ContentRevision,
    size: u64,
    requests: Mutex<Vec<(u64, u64)>>,
    /// Requests started and not yet finished or dropped (cancelled).
    active: AtomicUsize,
    behaviour: Mutex<Behaviour>,
}

/// Counts a request as active until it returns or is dropped.
struct Active<'a>(&'a AtomicUsize);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Backend {
    fn new(size: u64) -> Arc<Self> {
        Arc::new(Self {
            revision: revision("v1"),
            size,
            requests: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            behaviour: Mutex::new(Behaviour::default()),
        })
    }

    fn requests(&self) -> Vec<(u64, u64)> {
        let mut requests = self.requests.lock().unwrap().clone();
        requests.sort_unstable();
        requests
    }

    /// Holds requests at `offset` until the returned gate gets permits.
    fn gate(&self, offset: u64) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.behaviour.lock().unwrap().gate = Some((Arc::clone(&gate), offset));
        gate
    }
}

#[async_trait]
impl CloudContentBackend for Backend {
    async fn read_content(
        &self,
        request: &ContentReadRequest,
    ) -> BackendResult<ContentReadResponse> {
        let ContentReadRange::Range(range) = request.read_range() else {
            panic!("the reader asks for ranges only");
        };
        assert_eq!(request.revision(), &self.revision);
        self.requests
            .lock()
            .unwrap()
            .push((range.offset(), range.length()));
        self.active.fetch_add(1, Ordering::SeqCst);
        let _active = Active(&self.active);
        let (fail, wrong_revision, gate) = {
            let mut behaviour = self.behaviour.lock().unwrap();
            let fail = behaviour.fail_next > 0;
            behaviour.fail_next = behaviour.fail_next.saturating_sub(1);
            (fail, behaviour.wrong_revision, behaviour.gate.clone())
        };
        if let Some((gate, _)) = gate.filter(|(_, offset)| *offset == range.offset()) {
            gate.acquire().await.unwrap().forget();
        }
        if fail {
            return Err(CloudBackendError::new(
                CloudBackendErrorKind::TemporarilyUnavailable,
            ));
        }
        let served = if wrong_revision {
            revision("v2")
        } else {
            self.revision.clone()
        };
        let length = range.length().min(self.size.saturating_sub(range.offset()));
        ContentReadResponse::new(
            served,
            range.offset(),
            Bytes::from(content(range.offset(), length)),
            self.size,
        )
        .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidRequest))
    }
}

fn spawn(future: BoxFuture<'static, ()>) {
    drop(tokio::spawn(future));
}

fn drop_future(_future: BoxFuture<'static, ()>) {}

fn policy(chunk: u64, ahead: u16) -> ReadAheadPolicy {
    ReadAheadPolicy::new(NonZeroU64::new(chunk).unwrap(), ahead, 16).unwrap()
}

fn reader(backend: &Arc<Backend>, read_ahead: &ReadAhead) -> ContentReader {
    ContentReader::new(
        Arc::clone(backend) as Arc<dyn CloudContentBackend>,
        key(),
        revision("v1"),
        backend.size,
        read_ahead,
    )
}

/// Waits until the spawned read-ahead fetches have run.
async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

/// Small sequential reads return the exact bytes and fetch each chunk once, whole.
#[tokio::test]
async fn sequential_reads_fetch_each_chunk_once() {
    let backend = Backend::new(10 * 64 * KIB + 100);
    let read_ahead = ReadAhead::new(policy(64 * KIB, 0), 128 * KIB, spawn);
    let reader = reader(&backend, &read_ahead);
    let mut offset = 0;
    while offset < backend.size {
        let bytes = reader.read(offset, 4 * KIB).await.unwrap();
        let expected = (4 * KIB).min(backend.size - offset);
        assert_eq!(bytes.as_ref(), content(offset, expected).as_slice());
        offset += expected;
    }
    let chunks: Vec<(u64, u64)> = (0..11)
        .map(|index| {
            (
                index * 64 * KIB,
                (64 * KIB).min(backend.size - index * 64 * KIB),
            )
        })
        .collect();
    assert_eq!(backend.requests(), chunks);
}

/// A read spanning chunks joins them; reads at and past the end return nothing, a read across
/// the end returns the tail, and an empty file asks the backend nothing.
#[tokio::test]
async fn reads_span_chunks_and_stop_at_the_end() {
    let backend = Backend::new(3 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 0), 0, spawn);
    let reader = reader(&backend, &read_ahead);
    let bytes = reader.read(KIB - 10, KIB + 20).await.unwrap();
    assert_eq!(bytes.as_ref(), content(KIB - 10, KIB + 20).as_slice());
    assert_eq!(
        reader.read(3 * KIB - 5, 100).await.unwrap().as_ref(),
        content(3 * KIB - 5, 5).as_slice()
    );
    assert!(reader.read(3 * KIB, 1).await.unwrap().is_empty());
    assert!(reader.read(u64::MAX, u64::MAX).await.unwrap().is_empty());
    assert!(reader.read(0, 0).await.unwrap().is_empty());

    let empty = Backend::new(0);
    let reader = ContentReader::new(
        Arc::clone(&empty) as Arc<dyn CloudContentBackend>,
        key(),
        revision("v1"),
        0,
        &read_ahead,
    );
    assert!(reader.read(0, KIB).await.unwrap().is_empty());
    assert_eq!(empty.requests(), []);
}

/// One read (a header at offset 0) reads nothing ahead. Read-ahead starts on the second read in
/// a row that continues the last one and grows 1, 2, 4 chunks, up to the policy and never past
/// the end; every chunk is fetched once, and closing the reader returns every buffered byte.
#[tokio::test]
async fn read_ahead_starts_on_the_second_sequential_read_and_ramps_up() {
    let backend = Backend::new(16 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 3), 64 * KIB, spawn);
    let reader = reader(&backend, &read_ahead);
    reader.read(0, 512).await.unwrap();
    settle().await;
    assert_eq!(
        backend.requests(),
        [(0, KIB)],
        "a single read reads nothing ahead"
    );

    reader.read(512, 512).await.unwrap();
    settle().await;
    assert_eq!(backend.requests(), [(0, KIB), (KIB, KIB)], "1 ahead");
    reader.read(KIB, 512).await.unwrap();
    settle().await;
    assert_eq!(backend.requests().len(), 4, "2 ahead: chunks 2 and 3");
    reader.read(KIB + 512, 512).await.unwrap();
    settle().await;
    assert_eq!(
        backend.requests().len(),
        5,
        "3 ahead, the policy's cap: chunk 4"
    );

    let mut offset = 2 * KIB;
    while offset < 16 * KIB {
        reader.read(offset, 512).await.unwrap();
        settle().await;
        offset += 512;
    }
    let chunks: Vec<(u64, u64)> = (0..16).map(|index| (index * KIB, KIB)).collect();
    assert_eq!(backend.requests(), chunks);
    // Chunks behind the reader were dropped: going back fetches again.
    reader.read(0, 10).await.unwrap();
    assert_eq!(backend.requests().len(), 17);
    drop(reader);
    assert_eq!(read_ahead.budget_used(), 0);
}

/// Reads that start more than a chunk away from where the last ones ended do not read ahead.
#[tokio::test]
async fn random_reads_do_not_read_ahead() {
    let backend = Backend::new(16 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 4), 64 * KIB, spawn);
    let reader = reader(&backend, &read_ahead);
    for offset in [10 * KIB, 2 * KIB, 14 * KIB, 12 * KIB + 500] {
        reader.read(offset, 100).await.unwrap();
        settle().await;
    }
    assert_eq!(
        backend.requests(),
        [
            (2 * KIB, KIB),
            (10 * KIB, KIB),
            (12 * KIB, KIB),
            (14 * KIB, KIB)
        ]
    );
}

/// The kernel may send the pieces of one large read out of order: a read that starts within one
/// chunk of where the last ones ended, before or after, continues them and keeps the ramp.
#[tokio::test]
async fn reordered_pieces_of_a_sequential_read_keep_the_ramp() {
    let backend = Backend::new(16 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 4), 64 * KIB, spawn);
    let reader = reader(&backend, &read_ahead);
    for offset in [512, 0, KIB] {
        reader.read(offset, 512).await.unwrap();
        settle().await;
    }
    assert_eq!(
        backend.requests(),
        [(0, KIB), (KIB, KIB), (2 * KIB, KIB), (3 * KIB, KIB)],
        "the second piece arrived first, and the third read still reads 2 ahead"
    );
}

/// Every buffered byte of every reader counts against one budget, whatever the number of
/// readers: 64 idle readers that each read and read ahead never hold more than the budget.
#[tokio::test]
async fn many_idle_readers_stay_within_the_budget() {
    let backend = Backend::new(64 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 4), 8 * KIB, spawn);
    let mut readers = Vec::new();
    for _ in 0..64 {
        let reader = reader(&backend, &read_ahead);
        for offset in [0, 512, KIB, KIB + 512] {
            reader.read(offset, 512).await.unwrap();
            settle().await;
            assert!(
                read_ahead.budget_used() <= 8 * KIB,
                "{}",
                read_ahead.budget_used()
            );
        }
        readers.push(reader);
    }
    assert!(read_ahead.budget_used() <= 8 * KIB);
    drop(readers);
    assert_eq!(read_ahead.budget_used(), 0);
}

/// Read-ahead never evicts the chunks the same read is using: with room for two chunks, a
/// reader inside chunk 0 keeps chunk 0 and reads chunk 1 ahead, and does not trade chunk 0 for a
/// third chunk it would have to fetch back at once.
#[tokio::test]
async fn read_ahead_never_evicts_the_chunks_of_its_own_read() {
    let backend = Backend::new(16 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 4), 2 * KIB, spawn);
    let reader = reader(&backend, &read_ahead);
    for offset in [0, 10, 20, 30, 40] {
        assert_eq!(
            reader.read(offset, 10).await.unwrap().as_ref(),
            content(offset, 10).as_slice()
        );
        settle().await;
    }
    assert_eq!(backend.requests(), [(0, KIB), (KIB, KIB)]);
    assert_eq!(read_ahead.budget_used(), 2 * KIB);
}

/// Idle readers do not starve a new sequential reader: their chunks are the least recently used
/// and make room for its read-ahead.
#[tokio::test]
async fn idle_readers_do_not_starve_a_new_sequential_reader() {
    let backend = Backend::new(16 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 2), 3 * KIB, spawn);
    let idle = reader(&backend, &read_ahead);
    for offset in [0, 512, KIB] {
        idle.read(offset, 512).await.unwrap();
        settle().await;
    }
    assert_eq!(
        read_ahead.budget_used(),
        3 * KIB,
        "the idle reader filled the budget"
    );

    let active = reader(&backend, &read_ahead);
    for offset in [8 * KIB, 8 * KIB + 512, 9 * KIB] {
        active.read(offset, 512).await.unwrap();
        settle().await;
    }
    let new: Vec<(u64, u64)> = backend
        .requests()
        .into_iter()
        .filter(|request| request.0 >= 8 * KIB)
        .collect();
    assert_eq!(
        new,
        [
            (8 * KIB, KIB),
            (9 * KIB, KIB),
            (10 * KIB, KIB),
            (11 * KIB, KIB)
        ]
    );
    assert!(read_ahead.budget_used() <= 3 * KIB);
    drop(idle);
}

/// Read-ahead no read has asked for is cancelled when its reader closes and when the reader
/// jumps, forward or backward; its slot and budget return at once.
#[tokio::test]
async fn read_ahead_is_cancelled_on_close_and_seek() {
    let backend = Backend::new(64 * KIB);
    let gate = backend.gate(KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 1), 64 * KIB, spawn);
    let first = reader(&backend, &read_ahead);
    first.read(0, 10).await.unwrap();
    first.read(10, 10).await.unwrap();
    settle().await;
    assert_eq!(
        backend.active.load(Ordering::SeqCst),
        1,
        "chunk 1 is in flight"
    );
    assert_eq!(read_ahead.prefetches_in_flight(), 1);
    drop(first);
    settle().await;
    assert_eq!(
        backend.active.load(Ordering::SeqCst),
        0,
        "cancelled on close"
    );
    assert_eq!(read_ahead.prefetches_in_flight(), 0);
    assert_eq!(read_ahead.budget_used(), 0);

    // A forward jump from chunk 0 to chunk 5 cancels chunk 1, still in flight. It can only
    // finish through the gate, which stays closed.
    let second = reader(&backend, &read_ahead);
    second.read(0, 10).await.unwrap();
    second.read(10, 10).await.unwrap();
    settle().await;
    assert_eq!(backend.active.load(Ordering::SeqCst), 1);
    second.read(5 * KIB, 10).await.unwrap();
    settle().await;
    assert_eq!(
        backend.active.load(Ordering::SeqCst),
        0,
        "cancelled on a forward jump"
    );
    assert_eq!(read_ahead.prefetches_in_flight(), 0);
    drop(second);
    drop(gate);

    // A backward jump cancels the read-ahead ahead of the old position.
    let gate = backend.gate(9 * KIB);
    let third = reader(&backend, &read_ahead);
    third.read(8 * KIB, 10).await.unwrap();
    third.read(8 * KIB + 10, 10).await.unwrap();
    settle().await;
    assert_eq!(
        backend.active.load(Ordering::SeqCst),
        1,
        "chunk 9 is in flight"
    );
    third.read(0, 10).await.unwrap();
    settle().await;
    assert_eq!(
        backend.active.load(Ordering::SeqCst),
        0,
        "cancelled on a backward jump"
    );
    assert_eq!(read_ahead.prefetches_in_flight(), 0);
    drop(gate);
}

/// Read-ahead requests across all readers stay within the policy's cap; a reader that finds no
/// free slot reads ahead less, and its reads still work.
#[tokio::test]
async fn read_ahead_requests_stay_within_the_cap() {
    let backend = Backend::new(64 * KIB);
    let gate = backend.gate(KIB);
    let capped = ReadAheadPolicy::new(NonZeroU64::new(KIB).unwrap(), 4, 2).unwrap();
    let read_ahead = ReadAhead::new(capped, 64 * KIB, spawn);
    let readers: Vec<_> = (0..4).map(|_| reader(&backend, &read_ahead)).collect();
    for reader in &readers {
        reader.read(0, 10).await.unwrap();
        reader.read(10, 10).await.unwrap();
        settle().await;
        assert!(read_ahead.prefetches_in_flight() <= 2);
    }
    assert_eq!(read_ahead.prefetches_in_flight(), 2);
    gate.add_permits(64);
    for reader in &readers {
        assert_eq!(
            reader.read(KIB, 10).await.unwrap().as_ref(),
            content(KIB, 10).as_slice()
        );
    }
}

/// A spawner that runs nothing disables read-ahead in the background; the reads still work.
#[tokio::test]
async fn a_spawner_that_runs_nothing_only_loses_the_overlap() {
    let backend = Backend::new(4 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 2), 64 * KIB, drop_future);
    let reader = reader(&backend, &read_ahead);
    for offset in (0..4 * KIB).step_by(512) {
        assert_eq!(
            reader.read(offset, 512).await.unwrap().as_ref(),
            content(offset, 512).as_slice()
        );
    }
    assert_eq!(backend.requests().len(), 4);
}

/// A failed chunk fails the read that asked for it and is fetched again by the next one.
#[tokio::test]
async fn a_failed_chunk_is_fetched_again() {
    let backend = Backend::new(2 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 0), 64 * KIB, spawn);
    let reader = reader(&backend, &read_ahead);
    backend.behaviour.lock().unwrap().fail_next = 1;
    assert!(matches!(
        reader.read(0, 10).await,
        Err(ContentReadError::Backend(error))
            if error.kind() == CloudBackendErrorKind::TemporarilyUnavailable
    ));
    assert_eq!(
        reader.read(0, 10).await.unwrap().as_ref(),
        content(0, 10).as_slice()
    );
    assert_eq!(backend.requests(), [(0, KIB), (0, KIB)]);
}

/// A failed read-ahead is not reported: the read that later needs the chunk fetches it again.
#[tokio::test]
async fn a_failed_read_ahead_is_retried_by_the_read() {
    let backend = Backend::new(4 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 1), 64 * KIB, spawn);
    let reader = reader(&backend, &read_ahead);
    reader.read(0, 10).await.unwrap();
    backend.behaviour.lock().unwrap().fail_next = 1;
    reader.read(10, 10).await.unwrap();
    settle().await;
    assert_eq!(
        backend.requests(),
        [(0, KIB), (KIB, KIB)],
        "the read-ahead ran and failed"
    );
    // Read-ahead does not ask for the failed chunk again; only a read that needs it does.
    reader.read(20, 10).await.unwrap();
    reader.read(30, 10).await.unwrap();
    settle().await;
    assert_eq!(
        backend
            .requests()
            .iter()
            .filter(|request| request.0 == KIB)
            .count(),
        1
    );
    assert_eq!(
        reader.read(KIB, 10).await.unwrap().as_ref(),
        content(KIB, 10).as_slice()
    );
    assert_eq!(
        backend
            .requests()
            .iter()
            .filter(|request| request.0 == KIB)
            .count(),
        2,
        "fetched again"
    );
}

/// Bytes of another revision are a contract failure, never returned.
#[tokio::test]
async fn another_revision_is_refused() {
    let backend = Backend::new(2 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 0), 0, spawn);
    let reader = reader(&backend, &read_ahead);
    backend.behaviour.lock().unwrap().wrong_revision = true;
    assert!(matches!(
        reader.read(0, 10).await,
        Err(ContentReadError::Contract(_))
    ));
}

/// A budget below two chunks (0 included, as a writable mount uses) buffers nothing: each read
/// fetches exactly its own range, as without read-ahead, and nothing is read ahead.
#[tokio::test]
async fn a_budget_below_two_chunks_reads_only_the_requested_range() {
    for budget in [0, KIB, 2 * KIB - 1] {
        let backend = Backend::new(4 * KIB);
        let read_ahead = ReadAhead::new(policy(KIB, 4), budget, spawn);
        let reader = reader(&backend, &read_ahead);
        for offset in [0, 10, 20, KIB - 5] {
            assert_eq!(
                reader.read(offset, 10).await.unwrap().as_ref(),
                content(offset, 10).as_slice()
            );
            settle().await;
            assert_eq!(read_ahead.budget_used(), 0);
        }
        assert_eq!(
            backend.requests(),
            [(0, 10), (10, 10), (20, 10), (KIB - 5, 5), (KIB, 5)],
            "budget {budget}"
        );
    }
}

/// The policy's bounds, exactly at and one past each limit, and its narrowing to session
/// limits.
#[test]
fn policy_limits() {
    let max_chunk = NonZeroU64::new(MAX_READ_AHEAD_CHUNK_BYTES).unwrap();
    assert!(ReadAheadPolicy::new(max_chunk, MAX_READ_AHEAD_CHUNKS, u16::MAX).is_ok());
    assert!(matches!(
        ReadAheadPolicy::new(max_chunk.saturating_add(1), 0, 1),
        Err(CloudFilesCoreError::InvalidReadAheadPolicy { .. })
    ));
    assert!(matches!(
        ReadAheadPolicy::new(max_chunk, MAX_READ_AHEAD_CHUNKS + 1, 1),
        Err(CloudFilesCoreError::InvalidReadAheadPolicy { .. })
    ));
    assert_eq!(ReadAheadPolicy::default(), ReadAheadPolicy::DEFAULT);
    assert_eq!(ReadAheadPolicy::DEFAULT.chunk_bytes().get(), 1024 * KIB);
    assert_eq!(ReadAheadPolicy::DEFAULT.chunks_ahead(), 4);
    assert_eq!(ReadAheadPolicy::DEFAULT.max_prefetches(), 16);

    let limits = CloudFilesLimits {
        max_transfer_chunk: NonZeroUsize::new(256 * 1024),
        max_in_flight_requests: NonZeroUsize::new(3),
        ..CloudFilesLimits::default()
    };
    let narrowed = ReadAheadPolicy::DEFAULT.within(&limits);
    assert_eq!(narrowed.chunk_bytes().get(), 256 * KIB);
    assert_eq!(narrowed.chunks_ahead(), 2);
    assert_eq!(narrowed.max_prefetches(), 2);
    assert_eq!(
        ReadAheadPolicy::DEFAULT.within(&CloudFilesLimits::default()),
        ReadAheadPolicy::DEFAULT
    );
    let one_request = CloudFilesLimits {
        max_in_flight_requests: NonZeroUsize::new(1),
        ..CloudFilesLimits::default()
    };
    let none = ReadAheadPolicy::DEFAULT.within(&one_request);
    assert_eq!((none.chunks_ahead(), none.max_prefetches()), (0, 0));
}
