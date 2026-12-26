//! Cache groups: entries one call invalidates together, at a cost independent of their number.

use std::sync::Arc;
#[cfg(feature = "memory")]
use std::time::Duration;

/// How long a miss marker lasts, and how long a lookup keeps the generations it read alive: the
/// time a caller has to load the value and fill it. A fill after it stores nothing.
#[cfg(feature = "memory")]
pub(crate) const FILL_WINDOW: Duration = Duration::from_mins(1);

/// A group of cache entries that [`CacheBackend::invalidate_group`] invalidates as a whole.
///
/// The root is a `&'static str` chosen by code; children are any displayable value (an id, a
/// hash), so `CacheGroup::new("team_access").child(team_id)` is one group per team, inside the
/// group of all teams. Invalidating a group invalidates every group under it.
///
/// Segments are length-prefixed in the stored keys, so no choice of segment text can make two
/// different paths collide (`"a:b" / "c"` and `"a" / "b:c"` are different groups).
///
/// [`CacheBackend::invalidate_group`]: crate::CacheBackend::invalidate_group
///
/// A group is a path: a static root name, then any number of child segments, so groups nest
/// (`webdav_path` → `webdav_path/personal:7`). Every level owns a *generation*; an entry is stored
/// with the generations of all its levels (its *tag*) and is visible only while each of them is
/// still current. Invalidating a group drops its generation, one constant-time operation; the next
/// read of the group creates a fresh one, and entries written under the old one are never seen
/// again (they expire by their own TTL).
///
/// A generation is never reused: Redis draws a random 128-bit value, the memory backend counts.
/// So a generation that expires or is evicted only costs misses: entries tagged with it cannot
/// match the one that replaces it.
///
/// A read that misses hands back a [`GroupFill`]. Filling with it is a compare-and-set: it lands
/// only when no invalidation of the entry's groups and no delete of the entry happened since the
/// read, so a value loaded from the source of truth before a change can never be written back
/// after the change's invalidation (the read-then-backfill race).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CacheGroup {
    root: &'static str,
    /// Every segment, root first, each as an 8-byte big-endian length and its UTF-8 bytes.
    encoded: Arc<[u8]>,
    /// Where the encoding of each level ends, root first: level `i` is `encoded[..ends[i]]`.
    ends: Arc<[usize]>,
}

impl CacheGroup {
    /// A root group named by code.
    #[must_use]
    pub fn new(root: &'static str) -> Self {
        let mut encoded = Vec::with_capacity(root.len().saturating_add(8));
        push_segment(&mut encoded, root);
        let ends = Arc::from([encoded.len()]);
        Self {
            root,
            encoded: Arc::from(encoded),
            ends,
        }
    }

    /// The group `segment` inside this one.
    #[must_use]
    pub fn child(&self, segment: impl std::fmt::Display) -> Self {
        let text = segment.to_string();
        let mut encoded = Vec::with_capacity(
            self.encoded
                .len()
                .saturating_add(8)
                .saturating_add(text.len()),
        );
        encoded.extend_from_slice(&self.encoded);
        push_segment(&mut encoded, &text);
        let mut ends = Vec::with_capacity(self.ends.len().saturating_add(1));
        ends.extend_from_slice(&self.ends);
        ends.push(encoded.len());
        Self {
            root: self.root,
            encoded: Arc::from(encoded),
            ends: Arc::from(ends),
        }
    }

    /// How many levels the group has: 1 for a root.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.ends.len()
    }

    /// The encoding of each level, root first: the identity of its generation.
    #[cfg(feature = "memory")]
    #[expect(
        clippy::indexing_slicing,
        reason = "every end is the length `encoded` had when that level was pushed, and `encoded` only grows"
    )]
    pub(crate) fn levels(&self) -> impl ExactSizeIterator<Item = &[u8]> + '_ {
        self.ends.iter().map(|end| &self.encoded[..*end])
    }

    /// The encoding of this group's own level.
    #[cfg(feature = "memory")]
    pub(crate) fn own_level(&self) -> &[u8] {
        &self.encoded
    }

    /// The encoding of the root level.
    #[cfg(feature = "redis")]
    #[expect(
        clippy::indexing_slicing,
        reason = "every end is the length `encoded` had when that level was pushed, and `encoded` only grows"
    )]
    pub(crate) fn root_level(&self) -> &[u8] {
        let end = self.ends.first().copied().unwrap_or(self.encoded.len());
        &self.encoded[..end]
    }

    /// The identity of the entry `leaf` in this group.
    #[cfg(feature = "memory")]
    pub(crate) fn entry(&self, leaf: &str) -> Vec<u8> {
        let mut entry = Vec::with_capacity(
            self.encoded
                .len()
                .saturating_add(8)
                .saturating_add(leaf.len()),
        );
        entry.extend_from_slice(&self.encoded);
        push_segment(&mut entry, leaf);
        entry
    }
}

/// Shows the root and the depth only: child segments may hold identifiers of users or teams.
impl std::fmt::Debug for CacheGroup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CacheGroup")
            .field("root", &self.root)
            .field("depth", &self.depth())
            .finish_non_exhaustive()
    }
}

fn push_segment(encoded: &mut Vec<u8>, segment: &str) {
    // A `usize` length fits in 8 bytes on every supported target.
    let length = u64::try_from(segment.len()).unwrap_or(u64::MAX);
    encoded.extend_from_slice(&length.to_be_bytes());
    encoded.extend_from_slice(segment.as_bytes());
}

/// The result of [`CacheBackend::lookup_in_group`]: the entry's value, if one is cached, and the
/// [`GroupFill`] that may store a fresh one.
///
/// [`CacheBackend::lookup_in_group`]: crate::CacheBackend::lookup_in_group
#[derive(Debug)]
pub struct GroupLookup<T = Vec<u8>> {
    /// The cached value; `None` on a miss (and, through [`CacheExt::lookup`], when the cached
    /// value does not deserialize).
    ///
    /// [`CacheExt::lookup`]: crate::CacheExt::lookup
    pub value: Option<T>,
    /// Stores a value for the entry, unless the entry was invalidated or deleted since this
    /// lookup.
    pub fill: GroupFill,
}

impl GroupLookup {
    /// A miss whose fill stores nothing: the answer of a backend that keeps nothing.
    #[must_use]
    pub fn uncached() -> Self {
        Self {
            value: None,
            fill: GroupFill(FillGuard::Detached),
        }
    }
}

/// Permission to store one value for the entry a [`GroupLookup`] read, given to
/// [`CacheBackend::fill_in_group`].
///
/// It remembers the generations and the version of the entry the lookup saw; the fill lands only
/// while both are unchanged. Load the value from the source of truth *after* the lookup, so that
/// any change committed before the load either is in the loaded value or is followed by an
/// invalidation that makes the fill refuse.
///
/// It is `Clone`: a cloned fill compares the same guard as the original, so only the first of two
/// fills from one lookup can land, and the other stores nothing. Use it where a fill must travel
/// through a value shared by several tasks; it cannot forge a fill for another entry.
///
/// [`CacheBackend::fill_in_group`]: crate::CacheBackend::fill_in_group
#[derive(Clone)]
pub struct GroupFill(pub(crate) FillGuard);

/// Shows the kind of guard only, never the entry name.
impl std::fmt::Debug for GroupFill {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match &self.0 {
            #[cfg(feature = "redis")]
            FillGuard::Redis(_) => "redis",
            #[cfg(feature = "memory")]
            FillGuard::Memory(_) => "memory",
            FillGuard::Detached => "detached",
        };
        formatter.debug_tuple("GroupFill").field(&kind).finish()
    }
}

/// What a fill must still find for it to land.
#[derive(Clone)]
pub(crate) enum FillGuard {
    /// Issued by Redis: the raw generations and entry version the lookup saw.
    #[cfg(feature = "redis")]
    Redis(RedisFill),
    /// Issued by a memory group store (the memory backend, or the Redis backend's fallback).
    #[cfg(feature = "memory")]
    Memory(MemoryFill),
    /// Stores nothing.
    Detached,
}

/// A fill issued by Redis.
#[cfg(feature = "redis")]
#[derive(Clone)]
pub(crate) struct RedisFill {
    pub(crate) group: CacheGroup,
    pub(crate) leaf: Box<str>,
    /// The version of the entry (or of the miss marker) the lookup saw; the fill script checks
    /// it under the current generations.
    pub(crate) version: Vec<u8>,
}

/// A fill issued by a memory group store.
#[cfg(feature = "memory")]
#[derive(Clone)]
pub(crate) struct MemoryFill {
    /// The store that issued it: a fill never lands in another store.
    pub(crate) store: u64,
    pub(crate) entry: Box<[u8]>,
    pub(crate) levels: Box<[Box<[u8]>]>,
    /// The store's epoch, then the generations of the group's levels, root first.
    pub(crate) tag: Arc<[u64]>,
    pub(crate) version: u64,
}

#[cfg(all(test, feature = "memory"))]
mod tests;
