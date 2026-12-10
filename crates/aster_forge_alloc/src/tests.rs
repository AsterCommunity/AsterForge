#[cfg(not(feature = "jemalloc"))]
use std::{
    alloc::{GlobalAlloc, Layout},
    ptr,
    sync::{Mutex, MutexGuard},
};

#[cfg(not(feature = "jemalloc"))]
static TEST_ALLOC_LOCK: Mutex<()> = Mutex::new(());

#[cfg(not(feature = "jemalloc"))]
fn reset_tracking_counters() -> MutexGuard<'static, ()> {
    let guard = TEST_ALLOC_LOCK.lock().unwrap();
    super::ALLOCATED.store(0, std::sync::atomic::Ordering::Relaxed);
    super::PEAK.store(0, std::sync::atomic::Ordering::Relaxed);
    guard
}

#[cfg(not(feature = "jemalloc"))]
fn assert_stats_bytes(allocated: u64, peak: u64) {
    assert_eq!(
        super::stats(),
        super::AllocStats {
            allocated_bytes: Some(allocated),
            peak_bytes: Some(peak),
            resident_bytes: None,
        }
    );
}

/// The system allocator reports what it tracks, allocated and peak, and no resident size.
#[cfg(not(feature = "jemalloc"))]
#[test]
fn system_stats_report_allocated_and_peak_only() {
    let stats = super::stats();

    assert!(stats.allocated_bytes.is_some());
    assert!(stats.peak_bytes.is_some());
    assert_eq!(stats.resident_bytes, None);
}

#[cfg(not(feature = "jemalloc"))]
#[test]
fn record_alloc_updates_current_and_peak_bytes() {
    let _guard = reset_tracking_counters();

    super::record_alloc(256);
    assert_stats_bytes(256, 256);

    super::record_alloc(128);
    assert_stats_bytes(384, 384);
}

#[cfg(not(feature = "jemalloc"))]
#[test]
fn record_dealloc_reduces_current_without_lowering_peak() {
    let _guard = reset_tracking_counters();

    super::record_alloc(512);
    super::record_dealloc(128);

    assert_stats_bytes(384, 512);
}

#[cfg(not(feature = "jemalloc"))]
#[test]
fn tracking_alloc_records_alloc_and_dealloc() {
    let _guard = reset_tracking_counters();
    let allocator = super::TrackingAlloc;
    let layout = Layout::from_size_align(64, 8).unwrap();

    // SAFETY: `layout` is non-zero and valid. The returned pointer is checked
    // for null before use and released once with the same allocator and layout.
    let ptr = unsafe { allocator.alloc(layout) };
    assert!(!ptr.is_null());
    assert_stats_bytes(64, 64);

    // SAFETY: `ptr` was allocated by `allocator.alloc(layout)` above and has
    // not been deallocated yet.
    unsafe { allocator.dealloc(ptr, layout) };
    assert_stats_bytes(0, 64);
}

#[cfg(not(feature = "jemalloc"))]
#[test]
fn tracking_alloc_zeroed_returns_zeroed_memory_and_records_size() {
    let _guard = reset_tracking_counters();
    let allocator = super::TrackingAlloc;
    let layout = Layout::from_size_align(32, 8).unwrap();

    // SAFETY: `layout` is non-zero and valid. The returned pointer is checked
    // for null before reading and released once with the same allocator/layout.
    let ptr = unsafe { allocator.alloc_zeroed(layout) };
    assert!(!ptr.is_null());

    // SAFETY: `ptr` references `layout.size()` initialized bytes because
    // `alloc_zeroed` succeeded.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, layout.size()) };
    assert!(bytes.iter().all(|byte| *byte == 0));
    assert_stats_bytes(32, 32);

    // SAFETY: `ptr` was allocated by `allocator.alloc_zeroed(layout)` above
    // and has not been deallocated yet.
    unsafe { allocator.dealloc(ptr, layout) };
    assert_stats_bytes(0, 32);
}

#[cfg(not(feature = "jemalloc"))]
#[test]
fn tracking_alloc_realloc_grow_and_shrink_adjusts_counters() {
    let _guard = reset_tracking_counters();
    let allocator = super::TrackingAlloc;
    let initial_layout = Layout::from_size_align(16, 8).unwrap();

    // SAFETY: `initial_layout` is non-zero and valid. The returned pointer is
    // checked for null before use and remains owned until the final dealloc.
    let ptr = unsafe { allocator.alloc(initial_layout) };
    assert!(!ptr.is_null());

    // SAFETY: `ptr` references at least 16 writable bytes from the allocation above.
    unsafe { ptr::write_bytes(ptr, 0xAB, initial_layout.size()) };

    // SAFETY: `ptr` was allocated with `initial_layout` and has not been freed.
    let grown_ptr = unsafe { allocator.realloc(ptr, initial_layout, 64) };
    assert!(!grown_ptr.is_null());
    assert_stats_bytes(64, 64);

    // SAFETY: The first 16 bytes must remain valid after successful `realloc`.
    let preserved = unsafe { std::slice::from_raw_parts(grown_ptr, initial_layout.size()) };
    assert!(preserved.iter().all(|byte| *byte == 0xAB));

    let grown_layout = Layout::from_size_align(64, 8).unwrap();
    // SAFETY: `grown_ptr` was allocated by the successful realloc above with
    // `grown_layout.size()` bytes and has not been freed.
    let shrunk_ptr = unsafe { allocator.realloc(grown_ptr, grown_layout, 24) };
    assert!(!shrunk_ptr.is_null());
    assert_stats_bytes(24, 64);

    let shrunk_layout = Layout::from_size_align(24, 8).unwrap();
    // SAFETY: `shrunk_ptr` is the live pointer from the successful shrink and
    // `shrunk_layout` matches the new allocation size and alignment.
    unsafe { allocator.dealloc(shrunk_ptr, shrunk_layout) };
    assert_stats_bytes(0, 64);
}

#[cfg(not(feature = "jemalloc"))]
#[test]
fn tracking_alloc_realloc_same_size_leaves_counters_unchanged() {
    let _guard = reset_tracking_counters();
    let allocator = super::TrackingAlloc;
    let layout = Layout::from_size_align(40, 8).unwrap();

    // SAFETY: `layout` is non-zero and valid. The returned pointer is checked
    // for null before use and remains owned until the final dealloc.
    let ptr = unsafe { allocator.alloc(layout) };
    assert!(!ptr.is_null());
    assert_stats_bytes(40, 40);

    // SAFETY: `ptr` was allocated with `layout` and has not been freed. Passing
    // the existing allocation size exercises the equal-size realloc path.
    let same_size_ptr = unsafe { allocator.realloc(ptr, layout, layout.size()) };
    assert!(!same_size_ptr.is_null());
    assert_stats_bytes(40, 40);

    // SAFETY: `same_size_ptr` is the live pointer returned by realloc and
    // `layout` still matches the allocation size and alignment.
    unsafe { allocator.dealloc(same_size_ptr, layout) };
    assert_stats_bytes(0, 40);
}

/// jemalloc without its stats feature reads nothing, so every field is absent rather than zero.
#[cfg(all(feature = "jemalloc", not(feature = "jemalloc-stats")))]
#[test]
fn jemalloc_without_stats_reports_nothing() {
    assert_eq!(super::stats(), super::AllocStats::default());
}

/// jemalloc with stats reads allocated and resident, and has no peak.
#[cfg(feature = "jemalloc-stats")]
#[test]
fn jemalloc_stats_report_allocated_and_resident_only() {
    let stats = super::stats();

    assert!(stats.allocated_bytes.is_some());
    assert!(stats.resident_bytes.is_some());
    assert_eq!(stats.peak_bytes, None);
}
