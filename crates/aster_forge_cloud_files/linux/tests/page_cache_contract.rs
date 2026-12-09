//! Read-only file reads through `ContentReader`, and which handles may use the kernel page cache
//! when the remote revision changes (#453).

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
    LinuxInodeTable, LinuxPageCache, LinuxReadOnlyEngine, spawn_read_ahead,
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
}

/// Every byte of revision `name` at `offset`: the revision's first letter shifted by the offset.
fn byte(name: &str, offset: u64) -> u8 {
    name.as_bytes()[0].wrapping_add(u8::try_from(offset % 7).unwrap())
}

impl ChangingBackend {
    fn new(size: u64) -> Arc<Self> {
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

/// A changed remote file is never served stale to a later open: while a handle of the old
/// revision is open the new handle bypasses the page cache, each handle reads its own revision,
/// and once the old handles are gone the next open replaces the cache. Reopening the revision the
/// cache holds keeps it.
#[tokio::test]
async fn a_new_revision_never_shares_the_page_cache_with_the_old_one() {
    let backend = ChangingBackend::new(4096);
    let engine = backend.engine(read_ahead(0));

    let first = engine.open_file(file_inode()).await.unwrap();
    assert_eq!(first.page_cache(), LinuxPageCache::Replace);
    let second = engine.open_file(file_inode()).await.unwrap();
    assert_eq!(second.page_cache(), LinuxPageCache::Keep);

    backend.change("b2", 2048);
    let changed = engine.open_file(file_inode()).await.unwrap();
    assert_eq!(changed.page_cache(), LinuxPageCache::Bypass);
    let old = engine
        .read_file(file_inode(), first.handle(), 10, 4)
        .await
        .unwrap();
    let new = engine
        .read_file(file_inode(), changed.handle(), 10, 4)
        .await
        .unwrap();
    assert_eq!(
        old.as_ref(),
        (10..14).map(|o| byte("a1", o)).collect::<Vec<_>>()
    );
    assert_eq!(
        new.as_ref(),
        (10..14).map(|o| byte("b2", o)).collect::<Vec<_>>()
    );
    // Each handle keeps its revision's size.
    assert_eq!(
        engine
            .read_file(file_inode(), first.handle(), 4000, 200)
            .await
            .unwrap()
            .len(),
        96
    );
    assert!(
        engine
            .read_file(file_inode(), changed.handle(), 2048, 1)
            .await
            .unwrap()
            .is_empty()
    );

    engine.release_file(first.handle()).unwrap();
    // One old cached handle is still open.
    let still_bypassed = engine.open_file(file_inode()).await.unwrap();
    assert_eq!(still_bypassed.page_cache(), LinuxPageCache::Bypass);
    engine.release_file(second.handle()).unwrap();
    engine.release_file(changed.handle()).unwrap();
    engine.release_file(still_bypassed.handle()).unwrap();

    let replaced = engine.open_file(file_inode()).await.unwrap();
    assert_eq!(replaced.page_cache(), LinuxPageCache::Replace);
    engine.release_file(replaced.handle()).unwrap();
    let kept = engine.open_file(file_inode()).await.unwrap();
    assert_eq!(kept.page_cache(), LinuxPageCache::Keep);
    engine.release_file(kept.handle()).unwrap();
    // A released handle is stale; releasing it again changes no count.
    assert!(engine.release_file(kept.handle()).is_err());
    assert_eq!(
        engine.open_file(file_inode()).await.unwrap().page_cache(),
        LinuxPageCache::Keep
    );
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
            .read_file(file_inode(), opened.handle(), offset, 128 * 1024)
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
