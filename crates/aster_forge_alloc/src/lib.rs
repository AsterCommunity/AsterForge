//! Shared allocator tracking and memory statistics helpers.
//!
//! Applications still own their `#[global_allocator]` selection and any
//! platform-specific allocator configuration. This crate provides the reusable
//! pieces used by Aster services: a debug tracking allocator for system-allocator
//! builds, and a single `stats` API that reports either tracked system
//! allocation counters or jemalloc counters depending on enabled features.
#![cfg_attr(
    not(feature = "jemalloc"),
    expect(
        unsafe_code,
        reason = "The tracking allocator must implement the unsafe `GlobalAlloc` trait and forward \
                  raw pointers to `System`; the allocator contract has no safe form."
    )
)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

#[cfg(feature = "jemalloc-stats")]
mod epoch;

#[cfg(not(feature = "jemalloc"))]
use std::alloc::{GlobalAlloc, Layout, System};
#[cfg(not(feature = "jemalloc"))]
use std::sync::atomic::{AtomicUsize, Ordering};

/// Current tracked heap allocation in bytes for system-allocator builds.
#[cfg(not(feature = "jemalloc"))]
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
/// Peak tracked heap allocation in bytes for system-allocator builds.
#[cfg(not(feature = "jemalloc"))]
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// Heap statistics in bytes. Which fields are present depends on the allocator the build
/// selects, never on the call:
///
/// | Build | `allocated_bytes` | `peak_bytes` | `resident_bytes` |
/// | --- | --- | --- | --- |
/// | system allocator with `TrackingAlloc` | tracked | tracked | `None` |
/// | `jemalloc-stats` | jemalloc `stats.allocated` | `None` | jemalloc `stats.resident` |
/// | `jemalloc` alone | `None` | `None` | `None` |
///
/// A jemalloc read that fails is `None` too. The system counters only move when the product
/// installs `TrackingAlloc` (system-allocator builds) as its `#[global_allocator]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AllocStats {
    /// Bytes currently allocated.
    pub allocated_bytes: Option<u64>,
    /// The most bytes allocated at once since the process started.
    pub peak_bytes: Option<u64>,
    /// Bytes in physically resident pages the allocator maps.
    pub resident_bytes: Option<u64>,
}

/// Global allocator wrapper that records current and peak allocation sizes.
#[cfg(not(feature = "jemalloc"))]
pub struct TrackingAlloc;

#[cfg(not(feature = "jemalloc"))]
#[inline]
fn record_alloc(size: usize) {
    // The live total stays below `isize::MAX`; `wrapping_add` mirrors `fetch_add`, which wraps.
    let current = ALLOCATED
        .fetch_add(size, Ordering::Relaxed)
        .wrapping_add(size);
    PEAK.fetch_max(current, Ordering::Relaxed);
}

#[cfg(not(feature = "jemalloc"))]
#[inline]
fn record_dealloc(size: usize) {
    ALLOCATED.fetch_sub(size, Ordering::Relaxed);
}

#[cfg(not(feature = "jemalloc"))]
// SAFETY: `TrackingAlloc` delegates all allocation operations to `System` with
// caller-provided layouts and pointers unchanged, and only updates independent
// atomic counters after successful allocation-size changes.
unsafe impl GlobalAlloc for TrackingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `TrackingAlloc` preserves the caller's `GlobalAlloc::alloc`
        // contract and forwards the exact layout to the system allocator.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `TrackingAlloc` preserves the caller's `GlobalAlloc::alloc_zeroed`
        // contract and forwards the exact layout to the system allocator.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_dealloc(layout.size());
        // SAFETY: `TrackingAlloc` preserves the caller's `GlobalAlloc::dealloc`
        // contract and forwards the original pointer and layout unchanged.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `TrackingAlloc` preserves the caller's `GlobalAlloc::realloc`
        // contract and forwards the original pointer, layout, and requested size.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            match new_size.cmp(&layout.size()) {
                std::cmp::Ordering::Greater => record_alloc(new_size.abs_diff(layout.size())),
                std::cmp::Ordering::Less => record_dealloc(layout.size().abs_diff(new_size)),
                std::cmp::Ordering::Equal => {}
            }
        }
        new_ptr
    }
}

/// Heap statistics for system-allocator builds: the [`TrackingAlloc`] counters.
#[cfg(not(feature = "jemalloc"))]
#[must_use]
pub fn stats() -> AllocStats {
    AllocStats {
        allocated_bytes: Some(bytes(ALLOCATED.load(Ordering::Relaxed))),
        peak_bytes: Some(bytes(PEAK.load(Ordering::Relaxed))),
        resident_bytes: None,
    }
}

/// Heap statistics for `jemalloc-stats` builds, read after advancing the stats epoch.
#[cfg(feature = "jemalloc-stats")]
#[must_use]
pub fn stats() -> AllocStats {
    epoch::refresh();
    AllocStats {
        allocated_bytes: tikv_jemalloc_ctl::stats::allocated::read().ok().map(bytes),
        peak_bytes: None,
        resident_bytes: tikv_jemalloc_ctl::stats::resident::read().ok().map(bytes),
    }
}

/// Heap statistics for jemalloc builds without `jemalloc-stats`: nothing is read.
#[cfg(all(feature = "jemalloc", not(feature = "jemalloc-stats")))]
#[must_use]
pub fn stats() -> AllocStats {
    AllocStats::default()
}

/// A byte count as `u64`; `usize` is at most 64 bits on every supported target.
#[cfg(any(not(feature = "jemalloc"), feature = "jemalloc-stats"))]
fn bytes(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
