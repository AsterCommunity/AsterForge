//! Run with `cargo run --release -p aster_forge_metrics --features backend-prometheus --example recording_cost`.
//!
//! Single-threaded recording cost per observation, the same series recorded from several threads
//! at once binding per call (its series table is behind a mutex), and the same from pre-bound
//! handles (`bind` once, no series lookup, no lock): wall time per observation and aggregate
//! records per second show whether the lock contends across cores (#454).
#![expect(clippy::print_stdout, reason = "a cost probe prints its measurement")]
use aster_forge_metrics::{
    MetricDescriptor, MetricError, MetricResult, MetricsProvider, ProductCounter, ProductGauge,
    ProductHistogram,
};
use std::{hint::black_box, sync::Barrier, time::Instant};

/// Aggregate observations per second across all threads, in millions, from the per-observation
/// wall time the measurements return (already divided by the total observations of the run).
fn rate_mops(ns_per_observation: f64) -> f64 {
    1_000.0 / ns_per_observation
}

/// `count` as `f64` for the rate arithmetic (thread counts fit in `u32`).
fn count_f64(count: usize) -> f64 {
    f64::from(u32::try_from(count).unwrap_or(u32::MAX))
}

fn measure(label: &str, mut record: impl FnMut()) {
    const ITERATIONS: u32 = 1_000_000;
    for _ in 0..1000 {
        record();
    }
    let mut best = f64::INFINITY;
    for _ in 0..3 {
        let started = Instant::now();
        for _ in 0..ITERATIONS {
            record();
        }
        best = best.min(started.elapsed().as_secs_f64() * 1e9 / f64::from(ITERATIONS));
    }
    println!("{label}: {best:.1} ns/observation (warm series, best of 3)");
}

/// Records `ITERATIONS` observations per thread from `threads` threads at once, through `record`
/// with the label `label`, and returns the best wall ns per observation across 3 rounds.
fn measure_shared(
    threads: usize,
    iterations: u32,
    label: &str,
    record: impl Fn(&str) + Sync,
) -> f64 {
    let barrier = Barrier::new(threads);
    let record = &record;
    let barrier = &barrier;
    let mut best = f64::INFINITY;
    for _ in 0..3 {
        let started = Instant::now();
        std::thread::scope(|scope| {
            for index in 0..threads {
                let label = if label == "own" {
                    format!("thread-{index}")
                } else {
                    label.to_owned()
                };
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..iterations {
                        record(&label);
                    }
                });
            }
        });
        let elapsed = started.elapsed().as_secs_f64();
        let per_observation = elapsed * 1e9 / (count_f64(threads) * f64::from(iterations));
        best = best.min(per_observation);
    }
    best
}

/// Multi-threaded contention with a bind per call: the same warm series recorded by 1, 2, 4 and
/// 8 threads at once, once all on one label set and once each thread on its own label set (same
/// instrument).
fn contention(label: &str, record: impl Fn(&str) + Sync) {
    const ITERATIONS: u32 = 200_000;
    for threads in [1_usize, 2, 4, 8] {
        for index in 0..threads {
            for _ in 0..1000 {
                record(&format!("thread-{index}"));
            }
        }
        for _ in 0..1000 {
            record("shared");
        }
        let shared = measure_shared(threads, ITERATIONS, "shared", &record);
        let own = measure_shared(threads, ITERATIONS, "own", &record);
        println!(
            "{label} threads={threads}: shared {shared:.1} ns/op ({:.2} Mobs/s), own labels {own:.1} ns/op ({:.2} Mobs/s)",
            rate_mops(shared),
            rate_mops(own),
        );
    }
}

/// [`measure_shared`] over pre-bound handles: `handles[index]` records for thread `index`.
fn measure_bound<S: Sync>(
    threads: usize,
    handles: &[&S],
    iterations: u32,
    record: &(impl Fn(&S) + Sync),
) -> f64 {
    let barrier = Barrier::new(threads);
    let mut best = f64::INFINITY;
    for _ in 0..3 {
        let started = Instant::now();
        std::thread::scope(|scope| {
            for handle in handles.iter().take(threads) {
                let handle = *handle;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..iterations {
                        record(handle);
                    }
                });
            }
        });
        let elapsed = started.elapsed().as_secs_f64();
        best = best.min(elapsed * 1e9 / (count_f64(threads) * f64::from(iterations)));
    }
    best
}

/// Multi-threaded contention for pre-bound handles: 1, 2, 4 and 8 threads recording through one
/// shared bound handle, and each through its own bound handle of the same instrument. A bound
/// observation takes no lock, so the single-threaded and N-thread costs should stay close.
fn contention_bound<S: Sync>(label: &str, shared: &S, own: &[S], record: impl Fn(&S) + Sync) {
    const ITERATIONS: u32 = 200_000;
    let shared_handles: Vec<&S> = std::iter::repeat_n(shared, 8).collect();
    let own_handles: Vec<&S> = own.iter().collect();
    for threads in [1_usize, 2, 4, 8] {
        for _ in 0..1000 {
            record(shared);
        }
        for handle in own_handles.iter().take(threads) {
            for _ in 0..1000 {
                record(*handle);
            }
        }
        let shared_ns = measure_bound(threads, &shared_handles, ITERATIONS, &record);
        let own_ns = measure_bound(threads, &own_handles, ITERATIONS, &record);
        println!(
            "{label} bound threads={threads}: shared {shared_ns:.1} ns/op ({:.2} Mobs/s), own {own_ns:.1} ns/op ({:.2} Mobs/s)",
            rate_mops(shared_ns),
            rate_mops(own_ns),
        );
    }
}

fn main() -> MetricResult<()> {
    for enabled in [false, true] {
        let builder = MetricsProvider::builder();
        let provider = if enabled {
            builder.with_prometheus()?.build()?
        } else {
            builder.build()?
        };
        let handles = provider.register_batch(&[
            MetricDescriptor::counter("benchmark", "bytes_total", "Measured bytes.", &["mode"]),
            MetricDescriptor::gauge("benchmark", "active", "Active operations.", &["mode"]),
            MetricDescriptor::histogram(
                "benchmark",
                "duration_seconds",
                "Operation duration.",
                &["mode"],
            ),
        ])?;
        // `register_batch` returns one handle per descriptor, in order.
        let [counter, gauge, histogram] = handles.as_slice() else {
            return Err(MetricError::InvalidDescriptor);
        };
        let counter = ProductCounter::from_handle(counter.clone())?;
        let gauge = ProductGauge::from_handle(gauge.clone())?;
        let histogram = ProductHistogram::from_handle(histogram.clone())?;
        let mode = if enabled { "prometheus" } else { "noop" };
        measure(&format!("{mode}/counter"), || {
            black_box(&counter)
                .bind(black_box(&["direct"]))
                .inc(black_box(1));
        });
        measure(&format!("{mode}/gauge"), || {
            black_box(&gauge)
                .bind(black_box(&["direct"]))
                .set(black_box(1.0));
        });
        measure(&format!("{mode}/histogram"), || {
            black_box(&histogram)
                .bind(black_box(&["direct"]))
                .observe(black_box(0.01));
        });
        contention(&format!("{mode}/counter"), |label| {
            black_box(&counter)
                .bind(black_box(&[label]))
                .inc(black_box(1));
        });
        contention(&format!("{mode}/gauge"), |label| {
            black_box(&gauge)
                .bind(black_box(&[label]))
                .set(black_box(1.0));
        });
        contention(&format!("{mode}/histogram"), |label| {
            black_box(&histogram)
                .bind(black_box(&[label]))
                .observe(black_box(0.01));
        });
        let shared_counter = counter.bind(&["shared"]);
        let own_counters: Vec<_> = (0..8)
            .map(|index| counter.bind(&[&format!("thread-{index}")]))
            .collect();
        contention_bound(
            &format!("{mode}/counter"),
            &shared_counter,
            &own_counters,
            |bound| {
                black_box(bound).inc(black_box(1));
            },
        );
        let shared_gauge = gauge.bind(&["shared"]);
        let own_gauges: Vec<_> = (0..8)
            .map(|index| gauge.bind(&[&format!("thread-{index}")]))
            .collect();
        contention_bound(
            &format!("{mode}/gauge"),
            &shared_gauge,
            &own_gauges,
            |bound| {
                black_box(bound).set(black_box(1.0));
            },
        );
        let shared_histogram = histogram.bind(&["shared"]);
        let own_histograms: Vec<_> = (0..8)
            .map(|index| histogram.bind(&[&format!("thread-{index}")]))
            .collect();
        contention_bound(
            &format!("{mode}/histogram"),
            &shared_histogram,
            &own_histograms,
            |bound| {
                black_box(bound).observe(black_box(0.01));
            },
        );
    }
    Ok(())
}
