//! Peak heap and wall time of the request paths Forge runs, with backends that store nothing.
//! For PUT, PATCH, GET, LOCK, MKCOL and COPY/MOVE/DELETE every byte counted is the engine's own.
//! For PROPFIND the bench also plays the product that feeds the streamed 207 (one page of
//! entries, the item values), so its peak is the engine plus a minimal product driver, and its
//! resolve count is that driver's.
//!
//! `cargo bench -p aster_forge_webdav --bench resources [-- <scenario>...]` prints one line per
//! scenario: the peak heap above the starting point, the wall time, and the port calls the
//! request made. A counting global allocator measures the heap; it lives in this bench binary
//! only. Without `--bench` (`cargo test --all-targets` runs this binary too) it is a smoke run:
//! the same scenarios and assertions at small sizes.
//!
//! Scenarios: `get-1g`, `put-1m`, `put-1g`, `content-range-256m`, `patch-256m`, `lock`, `mkcol`,
//! `propfind-depth1-10k[-locks]`, `propfind-infinity-10k[-locks]`, `copy-10k`, `move-10k`,
//! `delete-10k`.

#![expect(
    clippy::print_stdout,
    reason = "a resource probe prints its measurement"
)]
#![expect(
    clippy::arithmetic_side_effects,
    reason = "bench code: a panic fails the bench"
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
use aster_forge_webdav::wire::headers::Depth;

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

/// The sizes of one run. `cargo bench` passes `--bench` and gets the measured sizes; any other
/// run (`cargo test --all-targets` runs this binary too) is a smoke run with small sizes and the
/// same assertions.
#[derive(Clone, Copy)]
struct Sizes {
    large_body: u64,
    small_body: u64,
    range_body: u64,
    /// Collections under `/root/`; each holds `files` files, and `files` more sit at the root.
    collections: usize,
    files: usize,
}

const MEASURED: Sizes = Sizes {
    large_body: GIB,
    small_body: MIB,
    range_body: 256 * MIB,
    collections: 100,
    files: 99,
};

const SMOKE: Sizes = Sizes {
    large_body: 4 * MIB,
    small_body: 64 * 1024,
    range_body: MIB,
    collections: 10,
    files: 9,
};

/// `collections` collections of `files` files, plus `files` files at the root: 10 100 resources
/// at the measured sizes.
fn tree(sizes: Sizes, locks_per_resource: usize) -> Tree {
    let mut sink = Sink::new(0);
    sink.locks_per_resource = locks_per_resource;
    Tree {
        collections: sizes.collections,
        files: sizes.files,
        sink,
    }
}

/// One collection with as many members as `tree` has resources below the root.
fn flat(sizes: Sizes, locks_per_resource: usize) -> Tree {
    let mut sink = Sink::new(0);
    sink.locks_per_resource = locks_per_resource;
    Tree {
        collections: 0,
        files: sizes.collections + sizes.files + sizes.collections * sizes.files,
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

/// A PROPFIND scenario: its calls, after checking that the 207 body was sent.
fn propfind_run(tree: Tree, depth: Depth) -> Calls {
    let (calls, sent) = propfind(tree, depth);
    assert!(sent > 0, "propfind: the 207 body is sent");
    calls
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let sizes = if arguments.iter().any(|argument| argument == "--bench") {
        MEASURED
    } else {
        println!("smoke run with small sizes; `cargo bench` measures the named sizes");
        SMOKE
    };
    let selected: Vec<&String> = arguments
        .iter()
        .filter(|argument| !argument.starts_with('-'))
        .collect();
    let scenarios: [(&str, &dyn Fn() -> Calls); 14] = [
        ("get-1g", &|| get(sizes.large_body)),
        ("put-1m", &|| put(sizes.small_body)),
        ("put-1g", &|| put(sizes.large_body)),
        ("content-range-256m", &|| content_range(sizes.range_body)),
        ("patch-256m", &|| patch(sizes.range_body)),
        ("lock", &lock),
        ("mkcol", &mkcol),
        ("propfind-depth1-10k", &|| {
            propfind_run(flat(sizes, 0), Depth::One)
        }),
        ("propfind-depth1-10k-locks", &|| {
            propfind_run(flat(sizes, 2), Depth::One)
        }),
        ("propfind-infinity-10k", &|| {
            propfind_run(tree(sizes, 0), Depth::Infinity)
        }),
        ("propfind-infinity-10k-locks", &|| {
            propfind_run(tree(sizes, 2), Depth::Infinity)
        }),
        ("copy-10k", &|| {
            mutation(&tree(sizes, 0), DavMutationOperation::Copy)
        }),
        ("move-10k", &|| {
            mutation(&tree(sizes, 0), DavMutationOperation::Move)
        }),
        ("delete-10k", &|| {
            mutation(&tree(sizes, 0), DavMutationOperation::Delete)
        }),
    ];
    for name in &selected {
        assert!(
            scenarios.iter().any(|(scenario, _)| scenario == name),
            "unknown scenario {name}"
        );
    }
    for (name, scenario) in scenarios {
        if selected.is_empty() || selected.iter().any(|item| *item == name) {
            report(name, &measure(scenario));
        }
    }
}
