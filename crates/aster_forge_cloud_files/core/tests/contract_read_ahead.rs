//! `ContentReader`: chunked reads, bounded read-ahead, one revision per reader, failure recovery,
//! and the sequential-read benchmark #453 asks for.

use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
    /// Answers this many requests with an unavailable error first.
    fail_next: usize,
    /// Answers with bytes of another revision.
    wrong_revision: bool,
    /// Per-request latency, then a link of this many bytes per second shared by all requests.
    latency: Option<(Duration, u64)>,
    /// Requests past offset 0 wait for a permit of this gate.
    gate: Option<Arc<tokio::sync::Semaphore>>,
}

struct Backend {
    revision: ContentRevision,
    size: u64,
    requests: Mutex<Vec<(u64, u64)>>,
    behaviour: Mutex<Behaviour>,
    link: tokio::sync::Mutex<()>,
}

impl Backend {
    fn new(size: u64) -> Arc<Self> {
        Arc::new(Self {
            revision: revision("v1"),
            size,
            requests: Mutex::new(Vec::new()),
            behaviour: Mutex::new(Behaviour::default()),
            link: tokio::sync::Mutex::new(()),
        })
    }

    fn requests(&self) -> Vec<(u64, u64)> {
        let mut requests = self.requests.lock().unwrap().clone();
        requests.sort_unstable();
        requests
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
        let (fail, wrong_revision, latency, gate) = {
            let mut behaviour = self.behaviour.lock().unwrap();
            let fail = behaviour.fail_next > 0;
            behaviour.fail_next = behaviour.fail_next.saturating_sub(1);
            (
                fail,
                behaviour.wrong_revision,
                behaviour.latency,
                behaviour.gate.clone(),
            )
        };
        if let Some(gate) = gate.filter(|_| range.offset() > 0) {
            gate.acquire().await.unwrap().forget();
        }
        if let Some((latency, bytes_per_second)) = latency {
            tokio::time::sleep(latency).await;
            let _link = self.link.lock().await;
            let micros = range.length() * 1_000_000 / bytes_per_second;
            tokio::time::sleep(Duration::from_micros(micros)).await;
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
    ReadAheadPolicy::new(NonZeroU64::new(chunk).unwrap(), ahead).unwrap()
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
    let read_ahead = ReadAhead::new(policy(64 * KIB, 0), 0, spawn);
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
    assert!(empty.requests().is_empty());
}

/// A sequential reader keeps exactly `chunks_ahead` chunks in flight ahead of it, never past the
/// end; the budget holds them and is released once the reader moves on or goes away.
#[tokio::test]
async fn a_sequential_reader_keeps_the_window_ahead() {
    let backend = Backend::new(8 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 3), 64 * KIB, spawn);
    let reader = reader(&backend, &read_ahead);
    reader.read(0, 512).await.unwrap();
    settle().await;
    assert_eq!(
        backend.requests(),
        [(0, KIB), (KIB, KIB), (2 * KIB, KIB), (3 * KIB, KIB)]
    );
    assert_eq!(read_ahead.budget_used(), 3 * KIB);

    // Continuing sequentially slides the window by one chunk; a chunk being read no longer
    // counts against the budget.
    reader.read(512, KIB).await.unwrap();
    settle().await;
    assert_eq!(backend.requests().len(), 5);
    assert_eq!(read_ahead.budget_used(), 3 * KIB);

    // Near the end the window stops at the last chunk, and every chunk was fetched once.
    let mut offset = 512 + KIB;
    while offset < 8 * KIB {
        reader.read(offset, 512).await.unwrap();
        settle().await;
        offset += 512;
    }
    let chunks: Vec<(u64, u64)> = (0..8).map(|index| (index * KIB, KIB)).collect();
    assert_eq!(backend.requests(), chunks);
    assert_eq!(read_ahead.budget_used(), 0);
    // Chunks behind the reader were dropped: going back fetches again.
    reader.read(0, 10).await.unwrap();
    assert_eq!(backend.requests().len(), 9);
    drop(reader);
    assert_eq!(read_ahead.budget_used(), 0);
}

/// A read away from where the last one ended does not read ahead.
#[tokio::test]
async fn random_reads_do_not_read_ahead() {
    let backend = Backend::new(16 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 4), 64 * KIB, spawn);
    let reader = reader(&backend, &read_ahead);
    reader.read(10 * KIB, 100).await.unwrap();
    settle().await;
    let first = backend.requests().len();
    reader.read(2 * KIB, 100).await.unwrap();
    settle().await;
    assert_eq!(backend.requests().len(), first + 1);
    assert!(backend.requests().contains(&(2 * KIB, KIB)));
}

/// Every reader of one `ReadAhead` shares its byte budget: with room for one chunk, two readers
/// read one chunk ahead between them, and none at all with a zero budget.
#[tokio::test]
async fn readers_share_one_budget() {
    let backend = Backend::new(16 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 4), KIB, spawn);
    let first = reader(&backend, &read_ahead);
    let second = reader(&backend, &read_ahead);
    first.read(0, 10).await.unwrap();
    second.read(0, 10).await.unwrap();
    settle().await;
    assert_eq!(read_ahead.budget_used(), KIB);
    // Two reads of chunk 0 and one read-ahead chunk.
    assert_eq!(backend.requests().len(), 3);
}

/// Memory stays bounded by the window: after a sequential pass over a large file, the reader
/// holds no more than its read and its read-ahead chunks.
#[tokio::test]
async fn memory_stays_within_the_window() {
    let backend = Backend::new(256 * KIB);
    let read_ahead = ReadAhead::new(policy(4 * KIB, 2), 1024 * KIB, spawn);
    let reader = reader(&backend, &read_ahead);
    let mut offset = 0;
    while offset < backend.size {
        reader.read(offset, KIB).await.unwrap();
        settle().await;
        assert!(
            read_ahead.budget_used() <= 2 * 4 * KIB,
            "{}",
            read_ahead.budget_used()
        );
        offset += KIB;
    }
    assert_eq!(backend.requests().len(), 64);
}

/// A read-ahead fetch still in flight keeps its budget after its reader closed: a new reader
/// cannot start a read-ahead the budget no longer covers. Its bytes return once it finishes.
#[tokio::test]
async fn a_fetch_in_flight_keeps_its_budget_after_the_reader_closes() {
    let backend = Backend::new(4 * KIB);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    backend.behaviour.lock().unwrap().gate = Some(Arc::clone(&gate));
    let read_ahead = ReadAhead::new(policy(KIB, 1), KIB, spawn);
    let first = reader(&backend, &read_ahead);
    first.read(0, 10).await.unwrap();
    settle().await;
    assert_eq!(read_ahead.budget_used(), KIB);
    drop(first);
    settle().await;
    assert_eq!(
        read_ahead.budget_used(),
        KIB,
        "the fetch of chunk 1 is still running"
    );

    let second = reader(&backend, &read_ahead);
    second.read(0, 10).await.unwrap();
    settle().await;
    assert_eq!(
        backend.requests(),
        [(0, KIB), (0, KIB), (KIB, KIB)],
        "no read-ahead past the budget"
    );

    gate.add_permits(16);
    settle().await;
    assert_eq!(read_ahead.budget_used(), 0);
    drop(second);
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

/// A failed chunk fails the read and is forgotten: the next read fetches it again.
#[tokio::test]
async fn a_failed_chunk_is_fetched_again() {
    let backend = Backend::new(2 * KIB);
    let read_ahead = ReadAhead::new(policy(KIB, 0), 0, spawn);
    let reader = reader(&backend, &read_ahead);
    backend.behaviour.lock().unwrap().fail_next = 1;
    assert!(matches!(
        reader.read(0, 10).await,
        Err(ContentReadError::Backend(error)) if error.kind() == CloudBackendErrorKind::TemporarilyUnavailable
    ));
    assert_eq!(
        reader.read(0, 10).await.unwrap().as_ref(),
        content(0, 10).as_slice()
    );
    assert_eq!(backend.requests(), [(0, KIB), (0, KIB)]);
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

/// The policy's bounds, exactly at and one past each limit, and its narrowing to session
/// limits.
#[test]
fn policy_limits() {
    let max_chunk = NonZeroU64::new(MAX_READ_AHEAD_CHUNK_BYTES).unwrap();
    assert!(ReadAheadPolicy::new(max_chunk, MAX_READ_AHEAD_CHUNKS).is_ok());
    assert!(matches!(
        ReadAheadPolicy::new(max_chunk.saturating_add(1), 0),
        Err(CloudFilesCoreError::InvalidReadAheadPolicy { .. })
    ));
    assert!(matches!(
        ReadAheadPolicy::new(max_chunk, MAX_READ_AHEAD_CHUNKS + 1),
        Err(CloudFilesCoreError::InvalidReadAheadPolicy { .. })
    ));
    assert_eq!(ReadAheadPolicy::default(), ReadAheadPolicy::DEFAULT);
    assert_eq!(ReadAheadPolicy::DEFAULT.chunk_bytes().get(), 1024 * KIB);
    assert_eq!(ReadAheadPolicy::DEFAULT.chunks_ahead(), 4);

    let limits = CloudFilesLimits {
        max_transfer_chunk: NonZeroUsize::new(256 * 1024),
        max_in_flight_requests: NonZeroUsize::new(3),
        ..CloudFilesLimits::default()
    };
    let narrowed = ReadAheadPolicy::DEFAULT.within(&limits);
    assert_eq!(narrowed.chunk_bytes().get(), 256 * KIB);
    assert_eq!(narrowed.chunks_ahead(), 2);
    assert_eq!(
        ReadAheadPolicy::DEFAULT.within(&CloudFilesLimits::default()),
        ReadAheadPolicy::DEFAULT
    );
    let one_request = CloudFilesLimits {
        max_in_flight_requests: NonZeroUsize::new(1),
        ..CloudFilesLimits::default()
    };
    assert_eq!(
        ReadAheadPolicy::DEFAULT.within(&one_request).chunks_ahead(),
        0
    );
}

/// Virtual seconds to read `size` bytes sequentially in `read_size` reads.
async fn sequential_read_time(reader: &ContentReader, size: u64, read_size: u64) -> Duration {
    let started = tokio::time::Instant::now();
    let mut offset = 0;
    while offset < size {
        let bytes = reader.read(offset, read_size).await.unwrap();
        assert_eq!(bytes.first(), Some(&byte_at(offset)));
        offset += read_size;
    }
    started.elapsed()
}

#[expect(
    clippy::print_stdout,
    reason = "benchmark: prints the numbers for the PR with --nocapture"
)]
fn report(old: Duration, new: Duration, size: u64) {
    let mib = f64::from(u32::try_from(size / (1024 * KIB)).unwrap());
    let mib_per_second = |elapsed: Duration| mib / elapsed.as_secs_f64();
    println!(
        "sequential 64 MiB, 128 KiB reads, 20 ms latency, 100 MiB/s link: per-read requests \
         {old:?} ({:.1} MiB/s), ContentReader 1 MiB x 4 ahead {new:?} ({:.1} MiB/s)",
        mib_per_second(old),
        mib_per_second(new)
    );
}

/// The benchmark: a 64 MiB file read sequentially in 128 KiB reads (FUSE's default maximum),
/// from a backend with 20 ms per request and a 100 MiB/s link shared by all requests, in virtual
/// time. One request per read (what the FUSE mount did with `DIRECT_IO`) against the default
/// reader: at least ten times faster.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore = "64 MiB under Miri exceeds its time budget")]
async fn sequential_read_is_an_order_of_magnitude_faster() {
    const SIZE: u64 = 64 * 1024 * KIB;
    const READ: u64 = 128 * KIB;
    let backend = Backend::new(SIZE);
    backend.behaviour.lock().unwrap().latency = Some((Duration::from_millis(20), 100 * 1024 * KIB));

    let per_read = ReadAhead::new(policy(READ, 0), 0, spawn);
    let old = sequential_read_time(&reader(&backend, &per_read), SIZE, READ).await;
    let read_ahead = ReadAhead::new(ReadAheadPolicy::DEFAULT, 64 * 1024 * KIB, spawn);
    let new = sequential_read_time(&reader(&backend, &read_ahead), SIZE, READ).await;
    report(old, new, SIZE);
    assert!(new * 10 <= old, "old {old:?}, new {new:?}");
}
