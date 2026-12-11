//! Chunked content reads with bounded read-ahead for one open revision.

use std::{
    num::NonZeroU64,
    sync::{Arc, Mutex, PoisonError},
};

use bytes::{Bytes, BytesMut};
use futures::{
    FutureExt,
    future::{BoxFuture, abortable, join_all},
};

use crate::{
    ByteRange, CloudBackendError, CloudBackendErrorKind, CloudContentBackend, CloudFilesCoreError,
    CloudFilesLimits, CloudItemKey, ContentReadRequest, ContentRevision,
};

mod cache;

use cache::{ChunkFuture, ChunkUse, SharedCache};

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
/// Most chunks a [`ReadAheadPolicy`] keeps in flight ahead of one reader.
pub const MAX_READ_AHEAD_CHUNKS: u16 = 64;

/// Runs a read-ahead fetch in the background, on the caller's runtime. Core owns no runtime: a
/// platform adapter passes the spawn function of its own (Linux: the current Tokio runtime). A
/// spawner that drops the future only disables read-ahead; the chunk is then fetched when a read
/// needs it.
pub type ReadAheadSpawner = fn(BoxFuture<'static, ()>);

/// How [`ContentReader`]s fetch: chunk size, how far one reader reads ahead, and how many
/// read-ahead requests all readers of one [`ReadAhead`] keep in flight together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadAheadPolicy {
    chunk_bytes: NonZeroU64,
    chunks_ahead: u16,
    max_prefetches: u16,
}

impl ReadAheadPolicy {
    /// 1 MiB chunks, up to 4 ahead of one reader, 16 read-ahead requests in flight in all.
    pub const DEFAULT: Self = Self {
        chunk_bytes: match NonZeroU64::new(1024 * 1024) {
            Some(bytes) => bytes,
            None => NonZeroU64::MIN,
        },
        chunks_ahead: 4,
        max_prefetches: 16,
    };

    /// A policy of `chunk_bytes` chunks, up to `chunks_ahead` of them fetched ahead of a
    /// sequential reader (`0` fetches only what reads need, in whole chunks), and at most
    /// `max_prefetches` read-ahead requests in flight across all readers.
    /// # Errors
    ///
    /// Returns an error when the chunk is larger than [`MAX_READ_AHEAD_CHUNK_BYTES`] or more
    /// than [`MAX_READ_AHEAD_CHUNKS`] chunks would be ahead.
    pub fn new(
        chunk_bytes: NonZeroU64,
        chunks_ahead: u16,
        max_prefetches: u16,
    ) -> crate::Result<Self> {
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
            max_prefetches,
        })
    }

    /// This policy within a session's limits: a chunk no larger than `max_transfer_chunk`, and
    /// read-ahead requests (one reader's, and all readers' together) below
    /// `max_in_flight_requests`, so read-ahead alone never takes the session's whole request
    /// limit. Reads that need bytes go through the platform's own request limit beside it.
    #[must_use]
    pub fn within(self, limits: &CloudFilesLimits) -> Self {
        let chunk_bytes = limits
            .max_transfer_chunk
            .and_then(|limit| NonZeroU64::new(u64::try_from(limit.get()).unwrap_or(u64::MAX)))
            .map_or(self.chunk_bytes, |limit| limit.min(self.chunk_bytes));
        let requests = limits
            .max_in_flight_requests
            .map(|limit| u16::try_from(limit.get().saturating_sub(1)).unwrap_or(u16::MAX));
        Self {
            chunk_bytes,
            chunks_ahead: requests.map_or(self.chunks_ahead, |cap| cap.min(self.chunks_ahead)),
            max_prefetches: requests
                .map_or(self.max_prefetches, |cap| cap.min(self.max_prefetches)),
        }
    }

    /// The chunk size in bytes.
    #[must_use]
    pub const fn chunk_bytes(self) -> NonZeroU64 {
        self.chunk_bytes
    }

    /// How many chunks are kept ahead of one sequential reader, at most.
    #[must_use]
    pub const fn chunks_ahead(self) -> u16 {
        self.chunks_ahead
    }

    /// How many read-ahead requests all readers keep in flight together, at most.
    #[must_use]
    pub const fn max_prefetches(self) -> u16 {
        self.max_prefetches
    }
}

impl Default for ReadAheadPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The readers of one provider: their policy, the chunk cache they share (its bytes never exceed
/// the budget) and the spawner that runs read-ahead fetches. Clones share the cache.
///
/// A native read is small (FUSE asks for 4 KiB to 1 MiB at a time) and a backend request is
/// slow (a round trip, often an HTTP range request). Reading each native request straight from
/// the backend makes a sequential read of a large file as slow as its request latency allows.
/// [`ContentReader`] fetches whole chunks instead and serves native reads from them; once a
/// reader has read sequentially twice it keeps the next chunks in flight (1, then 2, then 4, up
/// to the policy), so the latency of one overlaps the transfer of the others.
///
/// **Memory.** Every buffered chunk of every reader of one [`ReadAhead`] lives in one cache whose
/// bytes never exceed the budget: a chunk that does not fit after evicting the least recently
/// used chunks of any reader is not kept (a read still gets its bytes; a read-ahead chunk is not
/// fetched). So the bound holds with any number of open readers, idle ones included: an idle
/// reader's chunks are the first evicted. Beyond the budget, only the chunks of reads in flight
/// are held, by those reads. Under pressure the eviction can also take another active reader's
/// read-ahead (cancelled, fetched again when needed) or a chunk a read is still awaiting (that
/// read keeps it; a second read of it may request it again). A budget below two chunks
/// buffers nothing: each read fetches exactly its own range.
///
/// **Requests.** Read-ahead requests in flight are capped across all readers
/// ([`ReadAheadPolicy::max_prefetches`]); a reader that finds no free slot reads ahead less. A
/// read-ahead chunk no read has asked for is cancelled when it is dropped: when the reader jumps
/// elsewhere (or moves more than a chunk past it), when the cache evicts it, and when the reader
/// closes (or the mount goes away with it).
///
/// **Revisions and errors.** A reader serves exactly one [`ContentRevision`], like every other
/// content read: it never mixes bytes of two revisions, and a backend that no longer serves the
/// revision fails the read. A chunk whose fetch failed is never served: the next read that needs
/// it fetches it again, so a failed read-ahead costs a request, not an error. Read-ahead does
/// not ask for a failed chunk again; only a read that needs it does.
#[derive(Clone)]
pub struct ReadAhead {
    policy: ReadAheadPolicy,
    cache: Arc<SharedCache>,
    spawner: ReadAheadSpawner,
}

impl std::fmt::Debug for ReadAhead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadAhead")
            .field("policy", &self.policy)
            .field("budget_bytes", &self.cache.limit)
            .finish_non_exhaustive()
    }
}

impl ReadAhead {
    /// Readers under `policy`, buffering at most `budget_bytes` together, with read-ahead
    /// fetches run by `spawner`. A budget below two chunks buffers nothing: every read fetches
    /// exactly the bytes it asks for, as without read-ahead, and nothing is read ahead.
    #[must_use]
    pub fn new(policy: ReadAheadPolicy, budget_bytes: u64, spawner: ReadAheadSpawner) -> Self {
        Self {
            policy,
            cache: Arc::new(SharedCache::new(budget_bytes, policy.max_prefetches)),
            spawner,
        }
    }

    /// The policy readers follow.
    #[must_use]
    pub const fn policy(&self) -> ReadAheadPolicy {
        self.policy
    }

    /// Bytes buffered by all readers now: never more than the budget.
    #[must_use]
    pub fn budget_used(&self) -> u64 {
        self.cache.lock().used()
    }

    /// Read-ahead requests in flight now: never more than the policy's `max_prefetches`.
    #[must_use]
    pub fn prefetches_in_flight(&self) -> u16 {
        self.cache.prefetches_in_flight()
    }
}

/// Where a reader is: the end of its last read, and how many reads in a row continued it.
#[derive(Default)]
struct Cursor {
    next_offset: Option<u64>,
    run: u32,
}

/// Chunked reads of one content revision with bounded read-ahead (see the module docs).
pub struct ContentReader {
    backend: Arc<dyn CloudContentBackend>,
    key: CloudItemKey,
    revision: ContentRevision,
    size: u64,
    policy: ReadAheadPolicy,
    cache: Arc<SharedCache>,
    spawner: ReadAheadSpawner,
    id: u64,
    cursor: Mutex<Cursor>,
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

/// Closing a reader drops its buffered chunks and cancels its read-ahead.
impl Drop for ContentReader {
    fn drop(&mut self) {
        self.cache.lock().remove_reader_below(self.id, u64::MAX);
    }
}

impl ContentReader {
    /// A reader of `revision` of `key`, `size` bytes long as its metadata reports, sharing the
    /// cache and read-ahead of `read_ahead`.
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
            cache: Arc::clone(&read_ahead.cache),
            spawner: read_ahead.spawner,
            id: read_ahead.cache.reader_id(),
            cursor: Mutex::new(Cursor::default()),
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
    /// past it. A read holds the chunks it covers until it returns, so `length` should be a
    /// native read size (FUSE's `max_read`), not a whole file.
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
        let chunk = self.policy.chunk_bytes;
        // `offset < end` here, so `end - 1` never saturates.
        let needed = self.plan(offset, end, offset / chunk, end.saturating_sub(1) / chunk);
        let mut parts = Vec::with_capacity(needed.len());
        for result in
            join_all(needed.into_iter().map(|(start, future)| {
                future.map(move |result| result.map(|bytes| (start, bytes)))
            }))
            .await
        {
            parts.push(result?);
        }
        Ok(assemble(&parts, offset, end))
    }

    /// How far to read ahead after a read of `[offset, end)`: nothing until the second read in a
    /// row that continues the last ones, then 1, 2, 4, ... chunks up to the policy. A read
    /// continues them when it starts within one chunk of where they ended, either side: the
    /// kernel may send the pieces of one large application read out of order.
    fn advance(&self, offset: u64, end: u64) -> (bool, u64) {
        let chunk = self.policy.chunk_bytes.get();
        let mut cursor = self.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        let sequential = cursor
            .next_offset
            .is_some_and(|next| offset.abs_diff(next) <= chunk);
        cursor.run = if sequential {
            cursor.run.saturating_add(1)
        } else {
            0
        };
        cursor.next_offset = Some(if sequential {
            cursor.next_offset.map_or(end, |next| next.max(end))
        } else {
            end
        });
        let ahead = match cursor.run {
            0 => 0,
            run => 1_u64 << run.saturating_sub(1).min(15),
        };
        (sequential, ahead.min(u64::from(self.policy.chunks_ahead)))
    }

    /// Finds or fetches the chunks a read of `[offset, end)` needs, and starts the read-ahead.
    fn plan(&self, offset: u64, end: u64, first: u64, last: u64) -> Vec<(u64, ChunkFuture)> {
        let (sequential, ahead) = self.advance(offset, end);
        // Below two chunks there is no room to keep a chunk beside the next one: read only what
        // each read asks for, as without read-ahead, and read nothing ahead.
        let buffering = self.cache.limit >= self.policy.chunk_bytes.get().saturating_mul(2);
        let ahead = if buffering { ahead } else { 0 };
        // A read reaches here only below `size`, so `size - 1` never saturates.
        let last_chunk = self.size.saturating_sub(1) / self.policy.chunk_bytes;
        let mut cache = self.cache.lock();
        let plan = cache.begin();
        if sequential {
            // Chunks more than one chunk behind a sequential reader are not read again.
            cache.remove_reader_below(self.id, first.saturating_sub(1));
        } else {
            // A jump: read-ahead nobody has read yet is no longer on the reader's way.
            cache.cancel_unread(self.id, (first, last));
        }
        let chunk = self.policy.chunk_bytes.get();
        let mut needed = Vec::with_capacity(
            usize::try_from(last.saturating_sub(first).saturating_add(1)).unwrap_or(1),
        );
        for index in first..=last {
            let key = (self.id, index);
            let chunk_start = index.saturating_mul(chunk);
            let part = if let Some(future) = cache.touch(key, ChunkUse::Needed) {
                (chunk_start, future)
            } else if buffering && cache.make_room(self.chunk_len(index), self.cache.limit, plan) {
                // The whole chunk, kept for the next reads.
                let future = self.fetch(chunk_start, self.chunk_len(index)).shared();
                cache.insert(key, future.clone(), self.chunk_len(index), None);
                (chunk_start, future)
            } else {
                // No room to keep it: fetch only the bytes this read needs.
                let start = chunk_start.max(offset);
                let stop = chunk_start.saturating_add(self.chunk_len(index)).min(end);
                (
                    start,
                    self.fetch(start, stop.saturating_sub(start)).shared(),
                )
            };
            needed.push(part);
        }
        for index in last.saturating_add(1)..=last.saturating_add(ahead).min(last_chunk) {
            let key = (self.id, index);
            if cache.touch(key, ChunkUse::ReadAhead).is_some() {
                continue;
            }
            let bytes = self.chunk_len(index);
            if !cache.make_room(bytes, self.cache.limit, plan) {
                break;
            }
            let Some(slot) = self.cache.try_prefetch_slot() else {
                break;
            };
            let (fetch, abort) = abortable(self.fetch(index.saturating_mul(chunk), bytes));
            let future: ChunkFuture = fetch
                // Cancelled only while no read has asked for it, so no read awaits this error;
                // a later read finds the chunk gone and fetches it again.
                .map(|result| {
                    result.unwrap_or_else(|_| {
                        Err(
                            CloudBackendError::new(CloudBackendErrorKind::TemporarilyUnavailable)
                                .into(),
                        )
                    })
                })
                .boxed()
                .shared();
            (self.spawner)(future.clone().map(move |_| drop(slot)).boxed());
            cache.insert(key, future, bytes, Some(abort));
        }
        needed
    }

    fn chunk_len(&self, index: u64) -> u64 {
        let chunk = self.policy.chunk_bytes.get();
        let start = index.saturating_mul(chunk);
        chunk.min(self.size.saturating_sub(start))
    }

    fn fetch(&self, start: u64, length: u64) -> BoxFuture<'static, ContentReadResult<Bytes>> {
        let backend = Arc::clone(&self.backend);
        let range = ByteRange::new(start, length);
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
    }
}

/// The bytes of `[offset, end)` from consecutive parts, each with the file offset it starts at.
fn assemble(parts: &[(u64, Bytes)], offset: u64, end: u64) -> Bytes {
    let slice = |start: u64, bytes: &Bytes| {
        let from = usize::try_from(offset.saturating_sub(start)).unwrap_or(usize::MAX);
        let to = usize::try_from(end.saturating_sub(start)).unwrap_or(usize::MAX);
        bytes.slice(from.min(bytes.len())..to.min(bytes.len()))
    };
    if let [(index, bytes)] = parts {
        return slice(*index, bytes);
    }
    let total = usize::try_from(end.saturating_sub(offset)).unwrap_or(0);
    let mut joined = BytesMut::with_capacity(total);
    for (index, bytes) in parts {
        joined.extend_from_slice(&slice(*index, bytes));
    }
    joined.freeze()
}
