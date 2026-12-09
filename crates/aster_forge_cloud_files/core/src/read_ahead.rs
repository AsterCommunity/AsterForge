//! Chunked content reads with bounded read-ahead for one open revision.
//!
//! A native read is small (FUSE asks for 4 KiB to 1 MiB at a time) and a backend request is
//! slow (a round trip, often an HTTP range request). Reading each native request straight from
//! the backend makes a sequential read of a large file as slow as its request latency allows.
//! [`ContentReader`] fetches whole chunks instead, serves native reads from them, and while a
//! reader moves forward keeps the next few chunks in flight, so the latency of one overlaps the
//! transfer of the others.
//!
//! Memory is bounded twice. One reader keeps only the chunks of its current window: the chunks
//! a read needs, and the read-ahead chunks after them; chunks behind a sequential reader are
//! dropped. Read-ahead chunks also take bytes from the budget of their [`ReadAhead`], shared by
//! every reader of a provider, and a reader that cannot get them simply reads ahead less. Chunks
//! a read needs never wait for the budget: they are bounded by the reads in flight. A read-ahead
//! fetch the window has already dropped (the reader seeked away) still runs to its end; its bytes
//! are freed when it finishes, and its budget bytes with them.
//!
//! A reader serves exactly one [`ContentRevision`], like every other content read: it never
//! mixes bytes of two revisions, and a backend that no longer serves the revision fails the
//! read. A failed chunk is forgotten, so the next read of it asks the backend again.

use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::{Bytes, BytesMut};
use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};

use crate::{
    ByteRange, CloudBackendError, CloudContentBackend, CloudFilesCoreError, CloudFilesLimits,
    CloudItemKey, ContentReadRequest, ContentRevision,
};

/// Why a [`ContentReader`] read failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContentReadError {
    /// The product-owned content backend failed the revision-bound read; a revision the backend
    /// no longer serves is its `PreconditionFailed` or `NotFound`.
    #[error(transparent)]
    Backend(#[from] CloudBackendError),
    /// Backend bytes violated the requested revision, range, or size contract.
    #[error(transparent)]
    Contract(#[from] CloudFilesCoreError),
}

/// Result of a [`ContentReader`] read.
pub type ContentReadResult<T> = std::result::Result<T, ContentReadError>;

/// Largest chunk a [`ReadAheadPolicy`] accepts: a chunk is held in memory whole.
pub const MAX_READ_AHEAD_CHUNK_BYTES: u64 = 64 * 1024 * 1024;
/// Most chunks a [`ReadAheadPolicy`] keeps in flight ahead of a reader.
pub const MAX_READ_AHEAD_CHUNKS: u16 = 64;

/// Runs a read-ahead fetch in the background, on the caller's runtime. Core owns no runtime: a
/// platform adapter passes the spawn function of its own (Linux: the current Tokio runtime). A
/// spawner that drops the future only disables read-ahead; the chunk is then fetched when a read
/// needs it.
pub type ReadAheadSpawner = fn(BoxFuture<'static, ()>);

/// How a [`ContentReader`] fetches: chunk size and how many chunks it keeps ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadAheadPolicy {
    chunk_bytes: NonZeroU64,
    chunks_ahead: u16,
}

impl ReadAheadPolicy {
    /// 1 MiB chunks, 4 ahead: at most 4 MiB read ahead per reader, 5 requests in flight.
    pub const DEFAULT: Self = Self {
        chunk_bytes: match NonZeroU64::new(1024 * 1024) {
            Some(bytes) => bytes,
            None => NonZeroU64::MIN,
        },
        chunks_ahead: 4,
    };

    /// A policy of `chunk_bytes` chunks, `chunks_ahead` of them fetched ahead of a sequential
    /// reader (`0` fetches only what reads need, in whole chunks).
    /// # Errors
    ///
    /// Returns an error when the chunk is larger than [`MAX_READ_AHEAD_CHUNK_BYTES`] or more
    /// than [`MAX_READ_AHEAD_CHUNKS`] chunks would be ahead.
    pub fn new(chunk_bytes: NonZeroU64, chunks_ahead: u16) -> crate::Result<Self> {
        if chunk_bytes.get() > MAX_READ_AHEAD_CHUNK_BYTES {
            return Err(CloudFilesCoreError::InvalidReadAheadPolicy {
                reason: "chunk exceeds the read-ahead chunk limit",
            });
        }
        if chunks_ahead > MAX_READ_AHEAD_CHUNKS {
            return Err(CloudFilesCoreError::InvalidReadAheadPolicy {
                reason: "too many chunks ahead",
            });
        }
        Ok(Self {
            chunk_bytes,
            chunks_ahead,
        })
    }

    /// This policy within a session's limits: a chunk no larger than `max_transfer_chunk`, and
    /// no more requests in flight for one read-ahead window than `max_in_flight_requests`.
    #[must_use]
    pub fn within(self, limits: &CloudFilesLimits) -> Self {
        let chunk_bytes = limits
            .max_transfer_chunk
            .and_then(|limit| NonZeroU64::new(u64::try_from(limit.get()).unwrap_or(u64::MAX)))
            .map_or(self.chunk_bytes, |limit| limit.min(self.chunk_bytes));
        let chunks_ahead = limits
            .max_in_flight_requests
            .map_or(self.chunks_ahead, |limit| {
                let ahead = u16::try_from(limit.get().saturating_sub(1)).unwrap_or(u16::MAX);
                ahead.min(self.chunks_ahead)
            });
        Self {
            chunk_bytes,
            chunks_ahead,
        }
    }

    /// The chunk size in bytes.
    #[must_use]
    pub const fn chunk_bytes(self) -> NonZeroU64 {
        self.chunk_bytes
    }

    /// How many chunks are kept ahead of a sequential reader.
    #[must_use]
    pub const fn chunks_ahead(self) -> u16 {
        self.chunks_ahead
    }
}

impl Default for ReadAheadPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Read-ahead for every [`ContentReader`] of one provider: the policy, the byte budget all their
/// read-ahead chunks share, and the spawner that runs read-ahead fetches. Clones share the budget.
#[derive(Clone)]
pub struct ReadAhead {
    policy: ReadAheadPolicy,
    budget: Arc<ReadAheadBudget>,
    spawner: ReadAheadSpawner,
}

impl std::fmt::Debug for ReadAhead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadAhead")
            .field("policy", &self.policy)
            .field("budget_bytes", &self.budget.limit)
            .finish_non_exhaustive()
    }
}

impl ReadAhead {
    /// Read-ahead under `policy`, its chunks holding at most `budget_bytes` together, fetched in
    /// the background by `spawner`. A budget below one chunk disables read-ahead; reads still
    /// fetch whole chunks.
    #[must_use]
    pub fn new(policy: ReadAheadPolicy, budget_bytes: u64, spawner: ReadAheadSpawner) -> Self {
        Self {
            policy,
            budget: Arc::new(ReadAheadBudget {
                limit: budget_bytes,
                used: AtomicU64::new(0),
            }),
            spawner,
        }
    }

    /// The policy readers follow.
    #[must_use]
    pub const fn policy(&self) -> ReadAheadPolicy {
        self.policy
    }

    /// Bytes held by read-ahead chunks of every reader now.
    #[must_use]
    pub fn budget_used(&self) -> u64 {
        self.budget.used.load(Ordering::Acquire)
    }
}

/// The bytes all read-ahead chunks of a [`ReadAhead`] may hold together.
#[derive(Debug)]
struct ReadAheadBudget {
    limit: u64,
    used: AtomicU64,
}

impl ReadAheadBudget {
    fn try_reserve(self: &Arc<Self>, bytes: u64) -> Option<Arc<BudgetPermit>> {
        let mut used = self.used.load(Ordering::Acquire);
        loop {
            let next = used
                .checked_add(bytes)
                .filter(|total| *total <= self.limit)?;
            match self
                .used
                .compare_exchange_weak(used, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(actual) => used = actual,
            }
        }
        Some(Arc::new(BudgetPermit {
            budget: Arc::clone(self),
            bytes,
        }))
    }
}

/// Bytes of a read-ahead budget held by one read-ahead chunk. The window and the background fetch
/// share it, so the bytes return only once the chunk has left the window *and* its fetch has
/// finished: a reader that moves on or closes cannot free budget its fetch still uses.
#[derive(Debug)]
struct BudgetPermit {
    budget: Arc<ReadAheadBudget>,
    bytes: u64,
}

impl Drop for BudgetPermit {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

type ChunkFuture = Shared<BoxFuture<'static, ContentReadResult<Bytes>>>;

struct Chunk {
    future: ChunkFuture,
    /// Held while a read-ahead chunk waits ahead of the reader; dropped once a read needs it.
    /// The background fetch holds its own share until it finishes.
    permit: Option<Arc<BudgetPermit>>,
}

struct Window {
    chunks: BTreeMap<u64, Chunk>,
    /// Where the last read ended: a read starting there continues a sequential run.
    next_offset: u64,
}

/// Chunked reads of one content revision with bounded read-ahead (see the module docs).
pub struct ContentReader {
    backend: Arc<dyn CloudContentBackend>,
    key: CloudItemKey,
    revision: ContentRevision,
    size: u64,
    policy: ReadAheadPolicy,
    budget: Arc<ReadAheadBudget>,
    spawner: ReadAheadSpawner,
    window: Mutex<Window>,
}

impl std::fmt::Debug for ContentReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContentReader")
            .field("size", &self.size)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl ContentReader {
    /// A reader of `revision` of `key`, `size` bytes long as its metadata reports, reading
    /// ahead as `read_ahead` allows.
    #[must_use]
    pub fn new(
        backend: Arc<dyn CloudContentBackend>,
        key: CloudItemKey,
        revision: ContentRevision,
        size: u64,
        read_ahead: &ReadAhead,
    ) -> Self {
        Self {
            backend,
            key,
            revision,
            size,
            policy: read_ahead.policy,
            budget: Arc::clone(&read_ahead.budget),
            spawner: read_ahead.spawner,
            window: Mutex::new(Window {
                chunks: BTreeMap::new(),
                next_offset: 0,
            }),
        }
    }

    /// The revision every read returns bytes of.
    #[must_use]
    pub const fn revision(&self) -> &ContentRevision {
        &self.revision
    }

    /// The logical size of the revision.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Reads up to `length` bytes at `offset`: fewer only at the end of the file, none at or
    /// past it.
    /// # Errors
    ///
    /// Returns the backend's failure, or [`ContentReadError::Contract`] when the backend answered
    /// with bytes of another revision, offset or length. A failed chunk is fetched again by the
    /// next read that needs it.
    pub async fn read(&self, offset: u64, length: u64) -> ContentReadResult<Bytes> {
        if length == 0 || offset >= self.size {
            return Ok(Bytes::new());
        }
        let end = offset.saturating_add(length).min(self.size);
        let chunk = self.policy.chunk_bytes.get();
        let first = offset / chunk;
        let last = (end - 1) / chunk;
        let needed = self.plan(offset, end, first, last);
        let mut parts = Vec::with_capacity(needed.len());
        for (index, future) in needed {
            match future.clone().await {
                Ok(bytes) => parts.push((index, bytes)),
                Err(error) => {
                    self.forget(index, &future);
                    return Err(error);
                }
            }
        }
        Ok(assemble(&parts, offset, end, chunk))
    }

    /// Updates the window for a read of `[offset, end)` and returns the chunks it needs.
    fn plan(&self, offset: u64, end: u64, first: u64, last: u64) -> Vec<(u64, ChunkFuture)> {
        let chunk = self.policy.chunk_bytes.get();
        let ahead = u64::from(self.policy.chunks_ahead);
        let last_chunk = (self.size - 1) / chunk;
        let mut window = self.lock();
        let sequential = offset == window.next_offset || window.chunks.contains_key(&first);
        window.next_offset = end;
        // Keep only this read's chunks and the ones ahead of it: memory stays bounded however
        // the reader moves.
        let keep_until = last.saturating_add(ahead);
        window
            .chunks
            .retain(|index, _| *index >= first && *index <= keep_until);
        let mut needed = Vec::with_capacity(usize::try_from(last - first + 1).unwrap_or(1));
        for index in first..=last {
            let future = if let Some(existing) = window.chunks.get_mut(&index) {
                // Read now: bounded by the reads in flight, no longer by the budget.
                existing.permit = None;
                existing.future.clone()
            } else {
                let future = self.fetch(index);
                window.chunks.insert(
                    index,
                    Chunk {
                        future: future.clone(),
                        permit: None,
                    },
                );
                future
            };
            needed.push((index, future));
        }
        if sequential {
            for index in last.saturating_add(1)..=keep_until.min(last_chunk) {
                if window.chunks.contains_key(&index) {
                    continue;
                }
                let Some(permit) = self.budget.try_reserve(self.chunk_len(index)) else {
                    break;
                };
                let future = self.fetch(index);
                let fetch_permit = Arc::clone(&permit);
                (self.spawner)(future.clone().map(move |_| drop(fetch_permit)).boxed());
                window.chunks.insert(
                    index,
                    Chunk {
                        future,
                        permit: Some(permit),
                    },
                );
            }
        }
        needed
    }

    /// Drops a failed chunk, unless a later read already replaced it, so it is fetched again.
    fn forget(&self, index: u64, failed: &ChunkFuture) {
        let mut window = self.lock();
        if window
            .chunks
            .get(&index)
            .is_some_and(|chunk| chunk.future.ptr_eq(failed))
        {
            window.chunks.remove(&index);
        }
    }

    fn chunk_len(&self, index: u64) -> u64 {
        let chunk = self.policy.chunk_bytes.get();
        let start = index.saturating_mul(chunk);
        chunk.min(self.size.saturating_sub(start))
    }

    fn fetch(&self, index: u64) -> ChunkFuture {
        let backend = Arc::clone(&self.backend);
        let start = index.saturating_mul(self.policy.chunk_bytes.get());
        let range = ByteRange::new(start, self.chunk_len(index));
        let key = self.key.clone();
        let revision = self.revision.clone();
        let size = self.size;
        async move {
            let request = ContentReadRequest::range(key, revision, size, range?);
            let response = backend.read_content(&request).await?;
            request.validate_response(&response)?;
            Ok(response.into_parts().2)
        }
        .boxed()
        .shared()
    }

    fn lock(&self) -> MutexGuard<'_, Window> {
        self.window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The bytes of `[offset, end)` from consecutive chunks starting at chunk `parts[0].0`.
fn assemble(parts: &[(u64, Bytes)], offset: u64, end: u64, chunk: u64) -> Bytes {
    let slice = |index: u64, bytes: &Bytes| {
        let start = index.saturating_mul(chunk);
        let from = usize::try_from(offset.saturating_sub(start)).unwrap_or(usize::MAX);
        let to = usize::try_from(end.saturating_sub(start)).unwrap_or(usize::MAX);
        bytes.slice(from.min(bytes.len())..to.min(bytes.len()))
    };
    if let [(index, bytes)] = parts {
        return slice(*index, bytes);
    }
    let total = usize::try_from(end - offset).unwrap_or(0);
    let mut joined = BytesMut::with_capacity(total);
    for (index, bytes) in parts {
        joined.extend_from_slice(&slice(*index, bytes));
    }
    joined.freeze()
}
