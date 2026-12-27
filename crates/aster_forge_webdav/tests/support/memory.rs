//! An in-memory backend that behaves as RFC 4918 asks, for protocol tests of Forge's method
//! runners.
//!
//! It implements only the ports, the way a product does, and records every call, so a test can
//! show both the response and what Forge asked the backend to do.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_utils::http_validators::Existence;
use aster_forge_webdav::ports::backend::DavEntityTag;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;

use aster_forge_webdav::{
    path::DavPath,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavFileSystem, DavLock, DavLockAcquireRequest,
        DavLockAcquireResult, DavLockError, DavLockRemoval, DavLockRenewal, DavLockScope,
        DavLockSystem, DavMetaData, DavRandomWriteHandle, DavResolve, DavResolveError, DavTarget,
        DavWriteError, DavWriteHandle, DavWriteMode, DavWriteOptions, DavWriteSystem,
    },
    ports::credential::{DavLockFacts, DavMutationCredentials, DavPrincipalId},
    wire::headers::DavTreeDepth,
};

/// The clock of every lock: lock timeouts are measured from here.
pub const NOW: SystemTime = SystemTime::UNIX_EPOCH;

/// A target that holds only its path: this backend looks everything up by path.
#[derive(Debug)]
pub struct PathTarget(pub DavPath);

impl DavTarget for PathTarget {
    fn path(&self) -> &DavPath {
        &self.0
    }
}

/// The metadata of one resource.
#[derive(Debug, Clone)]
pub struct Meta {
    pub is_dir: bool,
    pub etag: Option<String>,
    pub len: u64,
}

impl DavMetaData for Meta {
    fn content_length(&self) -> u64 {
        self.len
    }

    fn modified(&self) -> Option<SystemTime> {
        Some(NOW)
    }

    fn is_dir(&self) -> bool {
        self.is_dir
    }

    fn etag(&self) -> Option<DavEntityTag> {
        self.etag
            .clone()
            .map(|etag| DavEntityTag::new(etag).expect("entity tag"))
    }
}

/// A lock that `creator` took on `root`, as the backend would store it, valid for an hour.
pub fn held(
    token: &str,
    root: &str,
    creator: &str,
    scope: DavLockScope,
    depth: DavTreeDepth,
) -> DavLock {
    DavLock {
        token: token.to_owned(),
        path: DavPath::new(root).expect("lock root"),
        creator: DavPrincipalId::new(creator),
        owner: None,
        timeout_at: Some(NOW + Duration::from_hours(1)),
        scope,
        depth,
    }
}

/// One port call, in the order Forge made them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Lock {
        path: String,
        scope: DavLockScope,
        depth: DavTreeDepth,
        timeout: Duration,
        creator: String,
    },
    Refresh {
        token: String,
        timeout: Duration,
    },
    Unlock {
        token: String,
    },
    CreateDir {
        path: String,
    },
    OpenWrite {
        path: String,
        /// The mode, with the entity tag a `ReplaceUnchanged` was evaluated against.
        mode: String,
        expected_length: Option<u64>,
    },
    Write {
        bytes: usize,
    },
    OpenRangeWrite {
        path: String,
        /// As for `OpenWrite`.
        mode: String,
    },
    WriteAt {
        offset: u64,
        bytes: usize,
    },
    Finish,
    Abort,
}

/// When [`Memory`]'s clock fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockFailure {
    /// Every reading.
    Always,
    /// Every reading after a lock or a refresh committed: a request that reads the clock once
    /// the lock exists fails after the commit.
    AfterCommit,
}

/// Resources by path (a collection without its trailing slash), and the locks on them.
pub struct Memory {
    collections: Mutex<BTreeSet<String>>,
    files: Arc<Mutex<BTreeMap<String, String>>>,
    contents: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    locks: Mutex<Vec<DavLock>>,
    calls: Arc<Mutex<Vec<Call>>>,
    next_token: Mutex<u32>,
    /// The most locks the backend stores; one more is [`DavLockError::LimitExceeded`].
    pub lock_limit: usize,
    /// Principals that may remove locks they did not create ([`DavLockSystem::may_remove_lock`]).
    pub lock_administrators: Vec<String>,
    /// A failure every port call but `resolve` returns, for the mapping of backend errors.
    pub failure: Option<DavBackendErrorKind>,
    /// A failure `lock` returns after it recorded its call, as a backend's transaction would.
    pub lock_failure: Option<DavLockError>,
    /// When the lock port's clock fails.
    pub clock_failure: Option<ClockFailure>,
    /// Whether `refresh` re-checks, in its transaction, that the lock has not expired and covers
    /// the target, as the port requires. A test sets this false to model a backend that lets an
    /// expired lock come back.
    pub refresh_rechecks_lock: bool,
    /// A failure `create_dir` returns after it recorded its call, as its transaction would.
    pub create_failure: Option<DavWriteError>,
    /// A failure `finish` returns, as the transaction that commits a write would.
    pub finish_failure: Option<DavWriteError>,
    /// Another request's write that commits this entity tag after Forge read the target's
    /// metadata and before the write opens: the race RFC 9110 §13.1.1 guards against.
    pub concurrent_commit: Option<&'static str>,
    /// The same, committing while the body uploads: after the last chunk, before `finish`.
    pub commit_during_upload: Option<&'static str>,
    next_version: Arc<Mutex<u32>>,
}

fn key(path: &DavPath) -> String {
    let trimmed = path.as_str().trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

impl Memory {
    /// A namespace with these collections (and the root) and these files, each with etag `"v1"`.
    pub fn new(collections: &[&str], files: &[&str]) -> Self {
        let mut all = collections
            .iter()
            .map(|path| key(&DavPath::new(path).expect("collection path")))
            .collect::<BTreeSet<_>>();
        all.insert("/".to_owned());
        Self {
            collections: Mutex::new(all),
            files: Arc::new(Mutex::new(
                files
                    .iter()
                    .map(|path| {
                        (
                            key(&DavPath::new(path).expect("file path")),
                            "v1".to_owned(),
                        )
                    })
                    .collect(),
            )),
            contents: Arc::new(Mutex::new(BTreeMap::new())),
            locks: Mutex::new(Vec::new()),
            calls: Arc::new(Mutex::new(Vec::new())),
            next_token: Mutex::new(0),
            lock_limit: usize::MAX,
            lock_administrators: Vec::new(),
            failure: None,
            lock_failure: None,
            clock_failure: None,
            refresh_rechecks_lock: true,
            create_failure: None,
            finish_failure: None,
            concurrent_commit: None,
            commit_during_upload: None,
            next_version: Arc::new(Mutex::new(1)),
        }
    }

    /// The entity tag and the bytes of the file at `path`, if one is mapped.
    pub fn file(&self, path: &str) -> Option<(String, Vec<u8>)> {
        let key = key(&DavPath::new(path).expect("path"));
        let etag = self.files.lock().expect("files").get(&key).cloned()?;
        let bytes = self
            .contents
            .lock()
            .expect("contents")
            .get(&key)
            .cloned()
            .unwrap_or_default();
        Some((etag, bytes))
    }

    /// Whether a collection is mapped at `path`.
    pub fn has_collection(&self, path: &str) -> bool {
        self.collections
            .lock()
            .expect("collections")
            .contains(&key(&DavPath::new(path).expect("path")))
    }

    /// Stores `lock` as if a request had created it.
    pub fn hold(&self, lock: DavLock) {
        self.locks.lock().expect("locks").push(lock);
    }

    /// The locks the backend stores now.
    pub fn locks(&self) -> Vec<DavLock> {
        self.locks.lock().expect("locks").clone()
    }

    /// The port calls Forge made, in order.
    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("calls").clone()
    }

    /// Gives the file at `path` the bytes `content`, keeping its entity tag.
    pub fn put_content(&self, path: &str, content: &[u8]) {
        self.contents
            .lock()
            .expect("contents")
            .insert(key(&DavPath::new(path).expect("path")), content.to_vec());
    }

    /// Whether a file is mapped at `path`.
    pub fn has_file(&self, path: &str) -> bool {
        self.files
            .lock()
            .expect("files")
            .contains_key(&key(&DavPath::new(path).expect("path")))
    }

    fn fail(&self) -> Result<(), DavBackendError> {
        self.failure
            .map_or(Ok(()), |kind| Err(DavBackendError::new(kind)))
    }

    fn record(&self, call: Call) {
        self.calls.lock().expect("calls").push(call);
    }

    fn lookup(&self, path: &DavPath) -> Option<Meta> {
        let key = key(path);
        if self.collections.lock().expect("collections").contains(&key) {
            return Some(Meta {
                is_dir: true,
                etag: None,
                len: 0,
            });
        }
        self.files
            .lock()
            .expect("files")
            .get(&key)
            .map(|etag| Meta {
                is_dir: false,
                etag: Some(etag.clone()),
                len: 0,
            })
    }

    /// The active locks that protect `path`, and at depth infinity anything below it.
    fn protecting(&self, path: &DavPath, depth: DavTreeDepth) -> Vec<DavLock> {
        self.locks
            .lock()
            .expect("locks")
            .iter()
            .filter(|lock| {
                lock.covers(path)
                    || (depth == DavTreeDepth::Infinity && path_below(&key(&lock.path), &key(path)))
            })
            .cloned()
            .collect()
    }
}

/// Whether `member` is strictly below `collection`.
fn path_below(member: &str, collection: &str) -> bool {
    if collection == "/" {
        return member != "/";
    }
    member
        .strip_prefix(collection)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The ports' work, done synchronously; the ports below answer with it at once.
impl Memory {
    fn create_dir_now(&self, path: &DavPath) -> Result<(), DavWriteError> {
        self.fail()?;
        self.record(Call::CreateDir {
            path: path.as_str().to_owned(),
        });
        if let Some(error) = &self.create_failure {
            return Err(error.clone());
        }
        if self.lookup(path).is_some() {
            return Err(DavBackendError::new(DavBackendErrorKind::AlreadyExists).into());
        }
        self.collections
            .lock()
            .expect("collections")
            .insert(key(path));
        Ok(())
    }

    fn lock_now(
        &self,
        request: &DavLockAcquireRequest<'_, PathTarget>,
    ) -> Result<DavLockAcquireResult, DavLockError> {
        self.fail()?;
        let path = request.target().path().clone();
        self.record(Call::Lock {
            path: path.as_str().to_owned(),
            scope: request.scope(),
            depth: request.depth(),
            timeout: request.timeout(),
            creator: request.creator().as_str().to_owned(),
        });
        if let Some(error) = &self.lock_failure {
            return Err(error.clone());
        }
        let existed = self.lookup(&path).is_some();
        if !existed {
            let parent = path.parent().unwrap_or_else(DavPath::root);
            if !self.lookup(&parent).is_some_and(|meta| meta.is_dir) {
                return Err(DavLockError::ParentMissing);
            }
            // RFC 4918 §7.4: the parent's locks, checked again in the "transaction".
            let parent_locks = self.protecting(&parent, DavTreeDepth::Zero);
            let roots = parent_locks
                .iter()
                .map(|lock| lock.path.segments().collect::<Vec<_>>())
                .collect::<Vec<_>>();
            let facts = parent_locks
                .iter()
                .zip(&roots)
                .map(|(lock, root)| DavLockFacts::new(lock, root))
                .collect::<Vec<_>>();
            let segments = parent.segments().collect::<Vec<_>>();
            if let Some(blocking) =
                request
                    .credentials()
                    .blocking_lock(&segments, DavTreeDepth::Zero, &facts, NOW)
            {
                return Err(DavLockError::ParentLocked(
                    blocking.refusal(&parent_locks[blocking.index()].path, &parent),
                ));
            }
        }
        // RFC 4918 §9.10.5: shared locks are compatible with each other, nothing else is.
        if let Some(conflict) = self
            .protecting(&path, request.depth())
            .into_iter()
            .find(|held| {
                held.scope == DavLockScope::Exclusive || request.scope() == DavLockScope::Exclusive
            })
        {
            return Err(DavLockError::Conflict {
                lock_root: conflict.path.clone(),
            });
        }
        if self.locks.lock().expect("locks").len() >= self.lock_limit {
            return Err(DavLockError::LimitExceeded);
        }
        if !existed {
            self.files
                .lock()
                .expect("files")
                .insert(key(&path), "empty".to_owned());
        }
        let token = {
            let mut next = self.next_token.lock().expect("token");
            *next += 1;
            format!("urn:uuid:memory-{next}")
        };
        let lock = DavLock {
            token,
            path,
            creator: Some(request.creator().clone()),
            owner: request.owner().cloned(),
            timeout_at: Some(NOW + request.timeout()),
            scope: request.scope(),
            depth: request.depth(),
        };
        self.hold(lock.clone());
        Ok(DavLockAcquireResult {
            lock,
            resource_before: if existed {
                Existence::Exists
            } else {
                Existence::Missing
            },
        })
    }

    fn unlock_now(&self, removal: DavLockRemoval<'_, PathTarget>) -> Result<(), DavLockError> {
        self.fail()?;
        self.record(Call::Unlock {
            token: removal.token().to_owned(),
        });
        self.locks
            .lock()
            .expect("locks")
            .retain(|lock| lock.token != removal.token());
        Ok(())
    }

    fn refresh_now(
        &self,
        renewal: DavLockRenewal<'_, PathTarget>,
    ) -> Result<DavLock, DavLockError> {
        self.fail()?;
        self.record(Call::Refresh {
            token: renewal.token().to_owned(),
            timeout: renewal.timeout(),
        });
        let mut locks = self.locks.lock().expect("locks");
        let lock = locks
            .iter_mut()
            .find(|lock| {
                lock.token == renewal.token()
                    && (!self.refresh_rechecks_lock
                        || (lock.covers(renewal.target().path())
                            && lock.timeout_at.is_none_or(|timeout_at| timeout_at > NOW)))
            })
            .ok_or(DavLockError::TokenMismatch)?;
        lock.timeout_at = Some(NOW + renewal.timeout());
        Ok(lock.clone())
    }

    fn members_now(&self, collection: &DavPath) -> Result<Vec<DavLock>, DavBackendError> {
        self.fail()?;
        let collection = key(collection);
        Ok(self
            .locks
            .lock()
            .expect("locks")
            .iter()
            .filter(|lock| {
                let root = key(&lock.path);
                root == collection
                    || path_below(&root, &collection)
                    || path_below(&collection, &root)
            })
            .cloned()
            .collect())
    }
}

/// A write that commits its bytes to the file in `finish`, and to nothing before.
pub struct MemoryWrite {
    key: String,
    buffer: Vec<u8>,
    /// What the target must still be at the commit, from the write's mode.
    expected: Expected,
    files: Arc<Mutex<BTreeMap<String, String>>>,
    contents: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    calls: Arc<Mutex<Vec<Call>>>,
    next_version: Arc<Mutex<u32>>,
    finish_failure: Option<DavWriteError>,
    commit_during_upload: Option<&'static str>,
}

/// A [`DavWriteMode`] as the handle keeps it for the commit: the version identity, not a borrow.
enum Expected {
    Anything,
    Missing,
    Existing,
    Etag(Option<String>),
}

impl Expected {
    fn of(mode: DavWriteMode<'_, Meta>) -> Self {
        match mode {
            DavWriteMode::CreateOrReplace => Self::Anything,
            DavWriteMode::CreateOnly => Self::Missing,
            DavWriteMode::ReplaceOnly => Self::Existing,
            DavWriteMode::ReplaceUnchanged(evaluated) => Self::Etag(evaluated.etag.clone()),
        }
    }

    /// RFC 9110 §13.1.1, §13.1.2: whether the mode holds for the file's current entity tag.
    fn holds(&self, current: Option<&String>) -> bool {
        match self {
            Self::Anything => true,
            Self::Missing => current.is_none(),
            Self::Existing => current.is_some(),
            Self::Etag(etag) => current.is_some() && current == etag.as_ref(),
        }
    }
}

impl DavWriteHandle for MemoryWrite {
    fn write_bytes(
        &mut self,
        buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> + Send + '_ {
        self.calls
            .lock()
            .expect("calls")
            .push(Call::Write { bytes: buf.len() });
        self.buffer.extend_from_slice(&buf);
        std::future::ready(Ok(()))
    }

    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        self.calls.lock().expect("calls").push(Call::Finish);
        if let Some(error) = self.finish_failure {
            return std::future::ready(Err(error));
        }
        let mut files = self.files.lock().expect("files");
        if let Some(etag) = self.commit_during_upload {
            files.insert(self.key.clone(), etag.to_owned());
            self.contents
                .lock()
                .expect("contents")
                .insert(self.key.clone(), b"concurrent".to_vec());
        }
        // The commit's transaction: the mode is checked here, where the write becomes visible.
        if !self.expected.holds(files.get(&self.key)) {
            return std::future::ready(Err(DavWriteError::PreconditionFailed));
        }
        let version = {
            let mut next = self.next_version.lock().expect("version");
            *next += 1;
            *next
        };
        files.insert(self.key.clone(), format!("v{version}"));
        self.contents
            .lock()
            .expect("contents")
            .insert(self.key, self.buffer);
        std::future::ready(Ok(()))
    }

    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> + Send {
        self.calls.lock().expect("calls").push(Call::Abort);
        std::future::ready(Ok(()))
    }
}

impl Memory {
    fn open_write_now(
        &self,
        path: &DavPath,
        mode: DavWriteMode<'_, Meta>,
        options: &DavWriteOptions,
    ) -> Result<MemoryWrite, DavWriteError> {
        self.fail()?;
        self.record(Call::OpenWrite {
            path: path.as_str().to_owned(),
            mode: match mode {
                DavWriteMode::ReplaceUnchanged(evaluated) => format!(
                    "ReplaceUnchanged({})",
                    evaluated.etag.as_deref().unwrap_or("")
                ),
                mode => format!("{mode:?}"),
            },
            expected_length: options.expected_length,
        });
        if let Some(etag) = self.concurrent_commit {
            self.files
                .lock()
                .expect("files")
                .insert(key(path), etag.to_owned());
            self.contents
                .lock()
                .expect("contents")
                .insert(key(path), b"concurrent".to_vec());
        }
        let expected = Expected::of(mode);
        // An early refusal only saves the upload; `finish` checks again where it commits.
        if !expected.holds(self.files.lock().expect("files").get(&key(path))) {
            return Err(DavWriteError::PreconditionFailed);
        }
        Ok(MemoryWrite {
            key: key(path),
            buffer: Vec::new(),
            expected,
            files: Arc::clone(&self.files),
            contents: Arc::clone(&self.contents),
            calls: Arc::clone(&self.calls),
            next_version: Arc::clone(&self.next_version),
            finish_failure: self.finish_failure.clone(),
            commit_during_upload: self.commit_during_upload,
        })
    }
}

/// A range write over a copy of the file, committed whole by `finish`.
pub struct MemoryRangeWrite {
    write: MemoryWrite,
    current_length: u64,
}

impl DavRandomWriteHandle for MemoryRangeWrite {
    fn current_length(&self) -> u64 {
        self.current_length
    }

    fn write_at(
        &mut self,
        offset: u64,
        buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> + Send + '_ {
        self.write.calls.lock().expect("calls").push(Call::WriteAt {
            offset,
            bytes: buf.len(),
        });
        let start = usize::try_from(offset).expect("test offsets fit");
        let end = start + buf.len();
        if self.write.buffer.len() < end {
            // sabre/dav: the gap "will be filled with NULL bytes".
            self.write.buffer.resize(end, 0);
        }
        self.write.buffer[start..end].copy_from_slice(&buf);
        std::future::ready(Ok(()))
    }

    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        self.write.finish()
    }

    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> + Send {
        self.write.abort()
    }
}

impl DavWriteSystem for Memory {
    type Handle = MemoryWrite;
    type RangeHandle = MemoryRangeWrite;
    type Version = Meta;

    fn version<'a>(&'a self, metadata: &'a Meta) -> Option<&'a Meta> {
        Some(metadata)
    }

    fn open_range_write<'a>(
        &'a self,
        target: &'a PathTarget,
        mode: DavWriteMode<'a, Meta>,
        options: DavWriteOptions,
    ) -> impl Future<Output = Result<MemoryRangeWrite, DavWriteError>> + Send + 'a {
        let path = target.path();
        let opened = self.open_write_now(path, mode, &options).map(|mut write| {
            let base = self
                .contents
                .lock()
                .expect("contents")
                .get(&key(path))
                .cloned()
                .unwrap_or_default();
            write.buffer = base;
            MemoryRangeWrite {
                current_length: u64::try_from(write.buffer.len()).expect("test lengths fit"),
                write,
            }
        });
        // Record the range open instead of the complete one `open_write_now` recorded.
        let mut calls = self.calls.lock().expect("calls");
        if let Some(Call::OpenWrite { path, mode, .. }) = calls.pop() {
            calls.push(Call::OpenRangeWrite { path, mode });
        }
        drop(calls);
        if opened.is_ok() && !self.has_file(path.as_str()) {
            return std::future::ready(Err(
                DavBackendError::new(DavBackendErrorKind::NotFound).into()
            ));
        }
        std::future::ready(opened)
    }

    fn open_write<'a>(
        &'a self,
        target: &'a PathTarget,
        mode: DavWriteMode<'a, Meta>,
        options: DavWriteOptions,
    ) -> impl Future<Output = Result<MemoryWrite, DavWriteError>> + Send + 'a {
        std::future::ready(self.open_write_now(target.path(), mode, &options))
    }
}

impl DavResolve for Memory {
    type Target = PathTarget;

    fn resolve(
        &self,
        path: &DavPath,
    ) -> impl Future<Output = Result<PathTarget, DavResolveError>> + Send {
        std::future::ready(Ok(PathTarget(path.clone())))
    }
}

impl DavFileSystem for Memory {
    type Metadata = Meta;

    fn metadata(
        &self,
        target: &PathTarget,
    ) -> impl Future<Output = Result<Meta, DavBackendError>> + Send {
        std::future::ready(self.fail().and_then(|()| {
            self.lookup(target.path())
                .ok_or(DavBackendError::new(DavBackendErrorKind::NotFound))
        }))
    }

    fn create_dir(
        &self,
        target: &PathTarget,
        _credentials: DavMutationCredentials,
    ) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready(self.create_dir_now(target.path()))
    }
}

impl DavLockSystem for Memory {
    type Target = PathTarget;

    fn now(&self) -> Result<SystemTime, DavBackendError> {
        let committed = || {
            self.calls()
                .iter()
                .any(|call| matches!(call, Call::Lock { .. } | Call::Refresh { .. }))
        };
        match self.clock_failure {
            Some(ClockFailure::Always) => Err(DavBackendError::new(DavBackendErrorKind::Internal)),
            Some(ClockFailure::AfterCommit) if committed() => {
                Err(DavBackendError::new(DavBackendErrorKind::Internal))
            }
            _ => Ok(NOW),
        }
    }

    fn lock(
        &self,
        request: DavLockAcquireRequest<'_, PathTarget>,
    ) -> impl Future<Output = Result<DavLockAcquireResult, DavLockError>> + Send {
        std::future::ready(self.lock_now(&request))
    }

    fn unlock(
        &self,
        removal: DavLockRemoval<'_, PathTarget>,
    ) -> impl Future<Output = Result<(), DavLockError>> + Send {
        std::future::ready(self.unlock_now(removal))
    }

    fn refresh(
        &self,
        renewal: DavLockRenewal<'_, PathTarget>,
    ) -> impl Future<Output = Result<DavLock, DavLockError>> + Send {
        std::future::ready(self.refresh_now(renewal))
    }

    fn may_remove_lock(
        &self,
        principal: &DavPrincipalId,
        _lock: &DavLock,
    ) -> impl Future<Output = Result<bool, DavBackendError>> + Send {
        std::future::ready(Ok(self
            .lock_administrators
            .iter()
            .any(|administrator| administrator == principal.as_str())))
    }

    fn discover(
        &self,
        target: &PathTarget,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready(
            self.fail()
                .map(|()| self.protecting(target.path(), DavTreeDepth::Zero)),
        )
    }

    fn discover_members(
        &self,
        collection: &PathTarget,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready(self.members_now(collection.path()))
    }

    fn conflicting_locks(
        &self,
        target: &PathTarget,
        depth: DavTreeDepth,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send {
        std::future::ready(self.fail().map(|()| self.protecting(target.path(), depth)))
    }
}
