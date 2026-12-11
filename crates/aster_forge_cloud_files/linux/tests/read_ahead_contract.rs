//! Read-only file reads through `ContentReader` (#453): chunked backend requests, one revision
//! per handle, and the throughput benchmark through `read_file`.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::map_err_ignore,
    reason = "test code: a panic fails the test"
)]

use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aster_forge_cloud_files_core::{
    BackendResult, ChangeCursor, ChangePage, CloudBackendError, CloudBackendErrorKind,
    CloudContentBackend, CloudContentMetadata, CloudFilesBackend, CloudFilesCapabilities,
    CloudItem, CloudItemId, CloudItemKey, CloudItemPage, CloudMetadataBackend, CloudNamespaceId,
    CloudRootId, CloudScope, ContentReadRange, ContentReadRequest, ContentReadResponse,
    ContentRevision, MetadataRevision, PageCursor, ReadAhead, ReadAheadPolicy,
};
use aster_forge_cloud_files_linux::{
    LINUX_ROOT_INODE, LinuxAttributePolicy, LinuxInode, LinuxInodeGeneration, LinuxInodeRecord,
    LinuxInodeTable, LinuxReadOnlyEngine, spawn_read_ahead,
};
use async_trait::async_trait;
use bytes::Bytes;

const MIB: u64 = 1024 * 1024;

/// One file whose revision the test replaces, as a remote change would.
struct ChangingBackend {
    root: CloudItem,
    file_key: CloudItemKey,
    /// The current revision name, and the size of its content.
    current: Mutex<(String, u64)>,
    requests: Mutex<Vec<(String, u64, u64)>>,
    /// Per-request latency, then a link of this many bytes per second shared by all requests.
    latency: Option<(Duration, u64)>,
    link: tokio::sync::Mutex<()>,
}

/// Every byte of revision `name` at `offset`: the revision's first letter shifted by the offset.
fn byte(name: &str, offset: u64) -> u8 {
    name.as_bytes()[0].wrapping_add(u8::try_from(offset % 7).unwrap())
}

impl ChangingBackend {
    fn new(size: u64) -> Arc<Self> {
        Self::with_latency(size, None)
    }

    fn with_latency(size: u64, latency: Option<(Duration, u64)>) -> Arc<Self> {
        let scope = CloudScope::new(
            CloudNamespaceId::new("page-cache").unwrap(),
            CloudRootId::new("root").unwrap(),
        );
        let root_key = CloudItemKey::new(scope.clone(), CloudItemId::new("root").unwrap());
        let root = CloudItem::directory(
            root_key,
            None,
            "root",
            MetadataRevision::from_slice(b"m").unwrap(),
        )
        .unwrap();
        Arc::new(Self {
            root,
            file_key: CloudItemKey::new(scope, CloudItemId::new("file").unwrap()),
            current: Mutex::new(("a1".to_owned(), size)),
            requests: Mutex::new(Vec::new()),
            latency,
            link: tokio::sync::Mutex::new(()),
        })
    }

    fn change(&self, name: &str, size: u64) {
        *self.current.lock().unwrap() = (name.to_owned(), size);
    }

    fn file(&self) -> CloudItem {
        let (name, size) = self.current.lock().unwrap().clone();
        CloudItem::file(
            self.file_key.clone(),
            self.root.key().item_id().clone(),
            "file.bin",
            MetadataRevision::from_slice(name.as_bytes()).unwrap(),
            CloudContentMetadata::new(
                ContentRevision::from_slice(name.as_bytes()).unwrap(),
                None,
                size,
            ),
        )
        .unwrap()
    }

    fn engine(self: &Arc<Self>, read_ahead: ReadAhead) -> LinuxReadOnlyEngine<Self> {
        let root = LinuxInodeRecord::new(
            self.root.key().clone(),
            LINUX_ROOT_INODE,
            LinuxInodeGeneration::new(1).unwrap(),
        );
        let file = LinuxInodeRecord::new(
            self.file_key.clone(),
            file_inode(),
            LinuxInodeGeneration::new(1).unwrap(),
        );
        LinuxReadOnlyEngine::new(
            Arc::clone(self),
            Arc::new(LinuxInodeTable::new(root, [file]).unwrap()),
            LinuxAttributePolicy::new(1000, 1000, 0o444, 0o555, Duration::from_secs(1)).unwrap(),
            read_ahead,
        )
    }
}

fn file_inode() -> LinuxInode {
    LinuxInode::new(2).unwrap()
}

#[async_trait]
impl CloudMetadataBackend for ChangingBackend {
    async fn get_item(&self, key: &CloudItemKey) -> BackendResult<CloudItem> {
        if key == self.root.key() {
            Ok(self.root.clone())
        } else if key == &self.file_key {
            Ok(self.file())
        } else {
            Err(CloudBackendError::new(CloudBackendErrorKind::NotFound))
        }
    }

    async fn list_children(
        &self,
        _parent: &CloudItemKey,
        _cursor: Option<&PageCursor>,
    ) -> BackendResult<CloudItemPage> {
        Ok(CloudItemPage::new(vec![self.file()], None))
    }

    async fn changes_since(
        &self,
        _scope: &CloudScope,
        _cursor: Option<&ChangeCursor>,
    ) -> BackendResult<ChangePage> {
        Err(CloudBackendError::new(CloudBackendErrorKind::Unsupported))
    }
}

/// Serves any revision it was asked for that it still knows, like a backend keeping old
/// revisions: here the two most recent names, `a1` and `b2`.
#[async_trait]
impl CloudContentBackend for ChangingBackend {
    async fn read_content(
        &self,
        request: &ContentReadRequest,
    ) -> BackendResult<ContentReadResponse> {
        let ContentReadRange::Range(range) = request.read_range() else {
            return Err(CloudBackendError::new(
                CloudBackendErrorKind::InvalidRequest,
            ));
        };
        let name = String::from_utf8(request.revision().as_bytes().to_vec()).unwrap();
        self.requests
            .lock()
            .unwrap()
            .push((name.clone(), range.offset(), range.length()));
        if let Some((latency, bytes_per_second)) = self.latency {
            tokio::time::sleep(latency).await;
            let _link = self.link.lock().await;
            let micros = range.length() * 1_000_000 / bytes_per_second;
            tokio::time::sleep(Duration::from_micros(micros)).await;
        }
        let size = request.expected_size();
        let end = (range.offset() + range.length()).min(size);
        let bytes: Vec<u8> = (range.offset()..end)
            .map(|offset| byte(&name, offset))
            .collect();
        ContentReadResponse::new(
            request.revision().clone(),
            range.offset(),
            Bytes::from(bytes),
            size,
        )
        .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::InvalidResponse))
    }
}

impl CloudFilesBackend for ChangingBackend {
    fn capabilities(&self) -> CloudFilesCapabilities {
        CloudFilesCapabilities::default()
    }
}

fn read_ahead(budget: u64) -> ReadAhead {
    ReadAhead::new(ReadAheadPolicy::DEFAULT, budget, spawn_read_ahead)
}

/// Every handle reads the revision it opened, through its own reader: a handle opened before a
/// remote change keeps the old revision and its size, one opened after gets the new one.
#[tokio::test]
async fn each_handle_reads_the_revision_it_opened() {
    let backend = ChangingBackend::new(4096);
    let engine = backend.engine(read_ahead(64 * MIB));

    let old = engine.open_file(file_inode()).await.unwrap();
    backend.change("b2", 2048);
    let new = engine.open_file(file_inode()).await.unwrap();
    let old_bytes = engine.read_file(file_inode(), old, 10, 4).await.unwrap();
    let new_bytes = engine.read_file(file_inode(), new, 10, 4).await.unwrap();
    assert_eq!(
        old_bytes.as_ref(),
        (10..14).map(|o| byte("a1", o)).collect::<Vec<_>>()
    );
    assert_eq!(
        new_bytes.as_ref(),
        (10..14).map(|o| byte("b2", o)).collect::<Vec<_>>()
    );
    assert_eq!(
        engine
            .read_file(file_inode(), old, 4000, 200)
            .await
            .unwrap()
            .len(),
        96
    );
    assert!(
        engine
            .read_file(file_inode(), new, 2048, 1)
            .await
            .unwrap()
            .is_empty()
    );
    engine.release_file(old).unwrap();
    engine.release_file(new).unwrap();
    assert!(engine.release_file(new).is_err());
}

/// Kernel-sized sequential reads (128 KiB) of a 5 MiB file reach the backend as whole 1 MiB
/// chunks, each requested once.
#[tokio::test]
async fn sequential_reads_reach_the_backend_in_chunks() {
    let backend = ChangingBackend::new(5 * MIB);
    let engine = backend.engine(read_ahead(64 * MIB));
    let opened = engine.open_file(file_inode()).await.unwrap();
    let mut offset = 0;
    while offset < 5 * MIB {
        let bytes = engine
            .read_file(file_inode(), opened, offset, 128 * 1024)
            .await
            .unwrap();
        assert_eq!(bytes.len(), 128 * 1024);
        assert_eq!(bytes[0], byte("a1", offset));
        offset += 128 * 1024;
    }
    let mut requests = backend.requests.lock().unwrap().clone();
    requests.sort_unstable();
    let chunks: Vec<(String, u64, u64)> = (0..5)
        .map(|index| ("a1".to_owned(), index * MIB, MIB))
        .collect();
    assert_eq!(requests, chunks);
}

/// Virtual time to read the whole file sequentially through `read_file` in `read` sized reads,
/// as the FUSE mount does.
async fn sequential_read_time(
    backend: &Arc<ChangingBackend>,
    read_ahead: ReadAhead,
    read: u32,
) -> Duration {
    let engine = backend.engine(read_ahead);
    let handle = engine.open_file(file_inode()).await.unwrap();
    let size = backend.current.lock().unwrap().1;
    let started = tokio::time::Instant::now();
    let mut offset = 0;
    while offset < size {
        let bytes = engine
            .read_file(file_inode(), handle, offset, read)
            .await
            .unwrap();
        assert_eq!(bytes[0], byte("a1", offset));
        offset += u64::from(read);
    }
    started.elapsed()
}

#[expect(
    clippy::print_stdout,
    reason = "benchmark: prints the numbers for the PR with --nocapture"
)]
fn report(size: u64, per_read: Duration, chunked: Duration, read_ahead: Duration) {
    let mib = f64::from(u32::try_from(size / MIB).unwrap());
    let rate = |elapsed: Duration| mib / elapsed.as_secs_f64();
    println!(
        "read_file, sequential 64 MiB in 128 KiB reads, 20 ms per request, 100 MiB/s link: \
         one request per read {per_read:?} ({:.1} MiB/s); 1 MiB chunks, no read-ahead \
         {chunked:?} ({:.1} MiB/s); 1 MiB chunks with read-ahead {read_ahead:?} ({:.1} MiB/s)",
        rate(per_read),
        rate(chunked),
        rate(read_ahead)
    );
}

/// The benchmark #453 asks for, through the engine's `read_file` and `spawn_read_ahead` as the
/// mount ships them: a 64 MiB file read sequentially in 128 KiB reads (FUSE's default maximum),
/// from a backend with 20 ms per request and a 100 MiB/s link shared by all requests, in virtual
/// time. One request per read (the mount before #453) against whole 1 MiB chunks without
/// read-ahead, and with the default read-ahead: at least ten times faster.
#[tokio::test(start_paused = true)]
async fn sequential_read_is_an_order_of_magnitude_faster() {
    const SIZE: u64 = 64 * MIB;
    const READ: u32 = 128 * 1024;
    let link = Some((Duration::from_millis(20), 100 * MIB));
    let per_read_policy =
        ReadAheadPolicy::new(NonZeroU64::new(u64::from(READ)).unwrap(), 0, 0).unwrap();
    let chunk_policy = ReadAheadPolicy::new(ReadAheadPolicy::DEFAULT.chunk_bytes(), 0, 0).unwrap();
    let per_read = sequential_read_time(
        &ChangingBackend::with_latency(SIZE, link),
        ReadAhead::new(per_read_policy, 0, spawn_read_ahead),
        READ,
    )
    .await;
    let chunked = sequential_read_time(
        &ChangingBackend::with_latency(SIZE, link),
        ReadAhead::new(chunk_policy, 64 * MIB, spawn_read_ahead),
        READ,
    )
    .await;
    let read_ahead = sequential_read_time(
        &ChangingBackend::with_latency(SIZE, link),
        ReadAhead::new(ReadAheadPolicy::DEFAULT, 64 * MIB, spawn_read_ahead),
        READ,
    )
    .await;
    report(SIZE, per_read, chunked, read_ahead);
    assert!(
        read_ahead * 10 <= per_read,
        "{per_read:?} vs {read_ahead:?}"
    );
    assert!(read_ahead < chunked, "{chunked:?} vs {read_ahead:?}");
}
