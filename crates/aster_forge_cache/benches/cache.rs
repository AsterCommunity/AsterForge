//! Benchmarks for Forge cache primitives.

use std::sync::Arc;

use aster_forge_cache::bloom::{BloomConfig, BloomFilter};
use aster_forge_cache::{CacheBackend, CacheGroup, MemoryCache};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

fn bench_bloom_check(c: &mut Criterion) {
    let filter = Arc::new(
        BloomFilter::new(BloomConfig::new(1_000, 0.001)).expect("valid Bloom configuration"),
    );
    let keys: Vec<String> = (0..1_000).map(|index| format!("key_{index}")).collect();
    filter.insert_many(keys.iter().map(String::as_str));

    c.bench_function("bloom/check_hit", |b| {
        b.iter(|| filter.contains("key_500"));
    });
    c.bench_function("bloom/check_miss", |b| {
        b.iter(|| filter.contains("nonexistent_key"));
    });
}

fn bench_bloom_insert(c: &mut Criterion) {
    let filter =
        BloomFilter::new(BloomConfig::new(100_000, 0.001)).expect("valid Bloom configuration");
    let counter = std::sync::atomic::AtomicU64::new(0);

    c.bench_function("bloom/insert", |b| {
        b.iter(|| {
            let index = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            filter.insert(&format!("key_{index}"));
        });
    });
}

fn bench_bloom_bulk_insert(c: &mut Criterion) {
    let mut group = c.benchmark_group("bloom/bulk_insert");
    for (size, throughput) in [(100_usize, 100_u64), (500, 500), (1_000, 1_000)] {
        let keys: Vec<String> = (0..size).map(|index| format!("bulk_key_{index}")).collect();
        group.throughput(Throughput::Elements(throughput));
        group.bench_with_input(BenchmarkId::new("keys", size), &keys, |b, keys| {
            b.iter_batched(
                || {
                    BloomFilter::new(BloomConfig::new(size, 0.001))
                        .expect("valid Bloom configuration")
                },
                |filter| filter.insert_many(keys.iter().map(String::as_str)),
                criterion::BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_memory_get(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().expect("Tokio runtime");
    let cache = Arc::new(MemoryCache::new(
        3_600,
        aster_forge_cache::CacheMetrics::disabled(),
    ));
    runtime.block_on(async {
        for index in 0..1_000 {
            cache
                .set_bytes(&format!("key_{index}"), vec![0x5a; 256], None)
                .await;
        }
    });

    c.bench_function("memory/get_hit", |b| {
        b.to_async(&runtime).iter(|| {
            let cache = Arc::clone(&cache);
            async move { cache.get_bytes("key_500").await }
        });
    });
    c.bench_function("memory/get_miss", |b| {
        b.to_async(&runtime).iter(|| {
            let cache = Arc::clone(&cache);
            async move { cache.get_bytes("missing").await }
        });
    });
}

fn bench_memory_set_and_delete(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().expect("Tokio runtime");
    let cache = Arc::new(MemoryCache::new(
        3_600,
        aster_forge_cache::CacheMetrics::disabled(),
    ));
    let counter = std::sync::atomic::AtomicU64::new(0);

    c.bench_function("memory/set", |b| {
        b.to_async(&runtime).iter(|| {
            let cache = Arc::clone(&cache);
            let index = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move {
                cache
                    .set_bytes(&format!("insert_{index}"), vec![0x5a; 256], None)
                    .await;
            }
        });
    });
    c.bench_function("memory/delete", |b| {
        b.to_async(&runtime).iter(|| {
            let cache = Arc::clone(&cache);
            let index = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move {
                let key = format!("delete_{index}");
                cache.set_bytes(&key, vec![0x5a; 256], None).await;
                cache.delete(&key).await;
            }
        });
    });
}

/// Invalidating a group costs the same whatever it holds: one generation is dropped, and no
/// entry is visited (the old `invalidate_prefix` iterated every key).
fn bench_memory_group_invalidation(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().expect("Tokio runtime");
    let mut group = c.benchmark_group("memory/invalidate_group");
    for entries in [1_000_usize, 10_000, 100_000] {
        let cache = Arc::new(MemoryCache::new(
            3_600,
            aster_forge_cache::CacheMetrics::disabled(),
        ));
        let cache_group = CacheGroup::new("bench").child(entries);
        runtime.block_on(async {
            for index in 0..entries {
                let leaf = index.to_string();
                let lookup = cache.lookup_in_group(&cache_group, &leaf).await;
                cache.fill_in_group(lookup.fill, vec![0x5a; 64], None).await;
            }
        });
        group.bench_with_input(BenchmarkId::new("entries", entries), &entries, |b, _| {
            // Every timed invalidation drops a live generation: an untimed lookup recreates it
            // first (the entries stay; only the generation is new).
            b.to_async(&runtime).iter_custom(|iterations| {
                let cache = Arc::clone(&cache);
                let cache_group = cache_group.clone();
                async move {
                    let mut timed = std::time::Duration::ZERO;
                    for _ in 0..iterations {
                        cache.lookup_in_group(&cache_group, "0").await;
                        let started = std::time::Instant::now();
                        cache.invalidate_group(&cache_group).await;
                        timed += started.elapsed();
                    }
                    timed
                }
            });
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_bloom_check,
    bench_bloom_insert,
    bench_bloom_bulk_insert,
    bench_memory_get,
    bench_memory_set_and_delete,
    bench_memory_group_invalidation,
);
criterion_main!(benches);
