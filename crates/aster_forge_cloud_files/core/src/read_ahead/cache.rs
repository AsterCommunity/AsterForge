//! The chunk cache every reader of one [`ReadAhead`](super::ReadAhead) shares: all buffered
//! bytes, counted against one budget and evicted least recently used first.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU16, AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use futures::future::{AbortHandle, BoxFuture, Shared};

use super::ContentReadResult;

pub(super) type ChunkFuture = Shared<BoxFuture<'static, ContentReadResult<Bytes>>>;

/// A chunk of one reader: the reader's id and the chunk's index.
pub(super) type ChunkKey = (u64, u64);

/// Why a read touches a cached chunk: a read needs its bytes now, or read-ahead looks past them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ChunkUse {
    Needed,
    ReadAhead,
}

struct Entry {
    future: ChunkFuture,
    bytes: u64,
    tick: u64,
    /// Cancels the background fetch of a read-ahead chunk no read has asked for yet. A chunk a
    /// read asked for is never cancelled: that read awaits it.
    abort: Option<AbortHandle>,
}

impl Entry {
    /// Whether the fetch finished with an error: such a chunk is fetched again, never served.
    fn failed(&self) -> bool {
        matches!(self.future.peek(), Some(Err(_)))
    }
}

#[derive(Default)]
pub(super) struct CacheState {
    used: u64,
    tick: u64,
    entries: BTreeMap<ChunkKey, Entry>,
    /// Entries by the tick of their last use, oldest first.
    lru: BTreeMap<u64, ChunkKey>,
}

impl CacheState {
    /// Starts one read's plan: entries used from now on are this plan's and are not evicted by
    /// it. Returns the first tick of the plan.
    pub(super) fn begin(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    /// The entry at `key`, marked used now. A failed entry is dropped when a read `needed` it,
    /// so that read fetches it again; for read-ahead it counts as present, so a failing backend
    /// is not asked again on every read.
    pub(super) fn touch(&mut self, key: ChunkKey, chunk_use: ChunkUse) -> Option<ChunkFuture> {
        if chunk_use == ChunkUse::Needed && self.entries.get(&key).is_some_and(Entry::failed) {
            self.remove(key);
            return None;
        }
        let tick = self.next_tick();
        let entry = self.entries.get_mut(&key)?;
        self.lru.remove(&entry.tick);
        entry.tick = tick;
        if chunk_use == ChunkUse::Needed {
            // Read now: a read owns the fetch, it is no longer cancellable read-ahead.
            entry.abort = None;
        }
        self.lru.insert(tick, key);
        Some(entry.future.clone())
    }

    /// Makes room for `bytes` within `limit` by evicting entries last used before `plan`;
    /// `false` when that is not enough.
    pub(super) fn make_room(&mut self, bytes: u64, limit: u64, plan: u64) -> bool {
        while self.used.saturating_add(bytes) > limit {
            let Some((&tick, &key)) = self.lru.first_key_value() else {
                return false;
            };
            if tick >= plan {
                return false;
            }
            self.remove(key);
        }
        true
    }

    pub(super) fn insert(
        &mut self,
        key: ChunkKey,
        future: ChunkFuture,
        bytes: u64,
        abort: Option<AbortHandle>,
    ) {
        self.remove(key);
        let tick = self.next_tick();
        self.used = self.used.saturating_add(bytes);
        self.lru.insert(tick, key);
        self.entries.insert(
            key,
            Entry {
                future,
                bytes,
                tick,
                abort,
            },
        );
    }

    /// Drops one entry, cancelling its fetch when no read asked for it.
    pub(super) fn remove(&mut self, key: ChunkKey) {
        if let Some(entry) = self.entries.remove(&key) {
            self.lru.remove(&entry.tick);
            self.used = self.used.saturating_sub(entry.bytes);
            if let Some(abort) = entry.abort {
                abort.abort();
            }
        }
    }

    /// Cancels `reader`'s read-ahead no read has asked for outside `keep` (inclusive): a reader
    /// that jumped no longer needs it.
    pub(super) fn cancel_unread(&mut self, reader: u64, keep: (u64, u64)) {
        let keys: Vec<ChunkKey> = self
            .entries
            .range((reader, 0)..=(reader, u64::MAX))
            .filter(|(key, entry)| entry.abort.is_some() && !(keep.0..=keep.1).contains(&key.1))
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            self.remove(key);
        }
    }

    /// Drops every entry of `reader` whose index is below `index` (`u64::MAX`: all of them).
    pub(super) fn remove_reader_below(&mut self, reader: u64, index: u64) {
        let keys: Vec<ChunkKey> = self
            .entries
            .range((reader, 0)..(reader, index))
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            self.remove(key);
        }
        if index == u64::MAX {
            // The range above stops short of the last possible index.
            self.remove((reader, u64::MAX));
        }
    }

    pub(super) fn used(&self) -> u64 {
        self.used
    }
}

/// What every reader of one `ReadAhead` shares.
pub(super) struct SharedCache {
    pub(super) limit: u64,
    pub(super) max_prefetches: u16,
    state: Mutex<CacheState>,
    prefetches: AtomicU16,
    next_reader: AtomicU64,
}

impl SharedCache {
    pub(super) fn new(limit: u64, max_prefetches: u16) -> Self {
        Self {
            limit,
            max_prefetches,
            state: Mutex::new(CacheState::default()),
            prefetches: AtomicU16::new(0),
            next_reader: AtomicU64::new(0),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn reader_id(&self) -> u64 {
        self.next_reader.fetch_add(1, Ordering::Relaxed)
    }

    /// Takes one of the process-wide read-ahead request slots, or `None` when all are in use.
    pub(super) fn try_prefetch_slot(self: &Arc<Self>) -> Option<PrefetchSlot> {
        let mut current = self.prefetches.load(Ordering::Acquire);
        loop {
            if current >= self.max_prefetches {
                return None;
            }
            match self.prefetches.compare_exchange_weak(
                current,
                // Below `max_prefetches`, checked above, so the increment never saturates.
                current.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(PrefetchSlot(Arc::clone(self))),
                Err(actual) => current = actual,
            }
        }
    }

    pub(super) fn prefetches_in_flight(&self) -> u16 {
        self.prefetches.load(Ordering::Acquire)
    }
}

/// One read-ahead request slot, returned when the background fetch ends (or is dropped).
pub(super) struct PrefetchSlot(Arc<SharedCache>);

impl Drop for PrefetchSlot {
    fn drop(&mut self) {
        self.0.prefetches.fetch_sub(1, Ordering::AcqRel);
    }
}
