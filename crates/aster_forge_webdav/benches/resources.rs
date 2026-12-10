//! Peak heap and wall time of the request paths Forge runs, with backends that store nothing, so
//! every byte counted is the engine's own.
//!
//! `cargo bench -p aster_forge_webdav --bench resources [-- <scenario>...]` prints one line per
//! scenario: the peak heap above the starting point, the wall time, and the port calls the
//! request made. A counting global allocator measures the heap; it lives in this bench binary
//! only.
//!
//! Scenarios: `get-1g`, `put-1m`, `put-1g`, `content-range-256m`, `patch-256m`, `lock`, `mkcol`,
//! `propfind-depth1-10k[-locks]`, `propfind-infinity-10k[-locks]`, `copy-10k`, `move-10k`,
//! `delete-10k`.

#![expect(
    clippy::print_stdout,
    reason = "a resource probe prints its measurement"
)]

#[path = "resources/backend.rs"]
mod backend;
#[expect(
    unsafe_code,
    reason = "a counting global allocator is the only way to see the engine's own heap peak"
)]
#[path = "resources/heap.rs"]
mod heap;
#[path = "resources/tree.rs"]
mod tree;
#[path = "resources/write.rs"]
mod write;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use aster_forge_webdav::methods::mutation::DavMutationOperation;

use crate::backend::{Calls, Sink};
use crate::heap::{CURRENT, PEAK};
use crate::tree::{Tree, mutation, propfind};
use crate::write::{GIB, MIB, content_range, get, lock, mkcol, patch, put};

/// One measured run: the heap peak above the start, the wall time, and its port calls.
struct Run {
    peak: usize,
    elapsed: Duration,
    calls: Calls,
}

fn measure(run: impl FnOnce() -> Calls) -> Run {
    let start = CURRENT.load(Ordering::Relaxed);
    PEAK.store(start, Ordering::Relaxed);
    let began = Instant::now();
    let calls = run();
    let elapsed = began.elapsed();
    Run {
        peak: PEAK.load(Ordering::Relaxed).saturating_sub(start),
        elapsed,
        calls,
    }
}

// --- Driver ----------------------------------------------------------------------------------

/// 10 000 entries: 100 collections of 99 files, plus 99 files at the root.
fn tree_10k(locks_per_resource: usize) -> Tree {
    let mut sink = Sink::new(0);
    sink.locks_per_resource = locks_per_resource;
    Tree {
        collections: 100,
        files: 99,
        sink,
    }
}

/// 10 000 members of one collection.
fn flat_10k(locks_per_resource: usize) -> Tree {
    let mut sink = Sink::new(0);
    sink.locks_per_resource = locks_per_resource;
    Tree {
        collections: 0,
        files: 10_000,
        sink,
    }
}

fn report(name: &str, run: &Run) {
    let calls = run.calls;
    println!(
        "{name:<28} peak {:>12} B  {:>9.1} ms  resolve {:>6}  metadata {:>6}  locks {:>6}  pages {:>5}  steps {:>6}",
        run.peak,
        run.elapsed.as_secs_f64() * 1000.0,
        calls.resolve,
        calls.metadata,
        calls.discover,
        calls.pages,
        calls.steps,
    );
}

fn main() {
    let selected: Vec<String> = std::env::args()
        .skip(1)
        .filter(|argument| !argument.starts_with('-'))
        .collect();
    let wanted = |name: &str| selected.is_empty() || selected.iter().any(|item| item == name);
    let scenarios: [(&str, &dyn Fn() -> Calls); 14] = [
        ("get-1g", &|| get(GIB)),
        ("put-1m", &|| put(MIB)),
        ("put-1g", &|| put(GIB)),
        ("content-range-256m", &|| content_range(256 * MIB)),
        ("patch-256m", &|| patch(256 * MIB)),
        ("lock", &lock),
        ("mkcol", &mkcol),
        ("propfind-depth1-10k", &|| propfind(&flat_10k(0), false)),
        ("propfind-depth1-10k-locks", &|| {
            propfind(&flat_10k(2), false)
        }),
        ("propfind-infinity-10k", &|| propfind(&tree_10k(0), true)),
        ("propfind-infinity-10k-locks", &|| {
            propfind(&tree_10k(2), true)
        }),
        ("copy-10k", &|| {
            mutation(&tree_10k(0), DavMutationOperation::Copy)
        }),
        ("move-10k", &|| {
            mutation(&tree_10k(0), DavMutationOperation::Move)
        }),
        ("delete-10k", &|| {
            mutation(&tree_10k(0), DavMutationOperation::Delete)
        }),
    ];
    for (name, scenario) in scenarios {
        if wanted(name) {
            report(name, &measure(scenario));
        }
    }
}
