#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_utils::time::ManualClock;

use super::*;

fn limit(period_micros: u64, burst: u32) -> GcraLimit {
    GcraLimit::new(
        Duration::from_micros(period_micros),
        NonZeroU32::new(burst).unwrap(),
    )
    .unwrap()
}

#[test]
fn limits_are_validated_at_both_sides_of_every_boundary() {
    let one = NonZeroU32::new(1).unwrap();
    assert_eq!(
        GcraLimit::new(Duration::ZERO, one),
        Err(GcraLimitError::PeriodTooShort)
    );
    assert_eq!(
        GcraLimit::new(Duration::from_nanos(999), one),
        Err(GcraLimitError::PeriodNotWholeMicroseconds)
    );
    assert_eq!(
        GcraLimit::new(Duration::from_nanos(1_001), one),
        Err(GcraLimitError::PeriodNotWholeMicroseconds)
    );
    assert!(GcraLimit::new(Duration::from_micros(1), one).is_ok());
    assert!(GcraLimit::new(MAX_GCRA_SPAN, one).is_ok());
    assert_eq!(
        GcraLimit::new(MAX_GCRA_SPAN + Duration::from_micros(1), one),
        Err(GcraLimitError::SpanTooLong)
    );
    let half = MAX_GCRA_SPAN / 2;
    assert!(GcraLimit::new(half, NonZeroU32::new(2).unwrap()).is_ok());
    assert_eq!(
        GcraLimit::new(half, NonZeroU32::new(3).unwrap()),
        Err(GcraLimitError::SpanTooLong)
    );
    assert_eq!(
        GcraLimit::new(Duration::MAX, NonZeroU32::MAX),
        Err(GcraLimitError::PeriodNotWholeMicroseconds)
    );
    assert_eq!(
        GcraLimit::new(Duration::from_secs(u64::MAX), NonZeroU32::MAX),
        Err(GcraLimitError::SpanTooLong)
    );
    let limit = GcraLimit::new(Duration::from_millis(1_500), NonZeroU32::new(4).unwrap()).unwrap();
    assert_eq!(limit.period(), Duration::from_millis(1_500));
    assert_eq!(limit.burst().get(), 4);
}

#[test]
fn now_is_whole_microseconds_within_range() {
    let epoch = DateTime::UNIX_EPOCH;
    assert_eq!(now_micros(epoch), Some(0));
    assert_eq!(
        now_micros(epoch + chrono::TimeDelta::nanoseconds(1_999)),
        Some(1)
    );
    assert_eq!(now_micros(epoch - chrono::TimeDelta::microseconds(1)), None);
    assert_eq!(
        now_micros(at_micros(MAX_GCRA_NOW_MICROS)),
        Some(MAX_GCRA_NOW_MICROS)
    );
    assert_eq!(now_micros(at_micros(MAX_GCRA_NOW_MICROS + 1)), None);
}

#[test]
fn stored_values_parse_only_canonical_integers_below_two_to_the_53() {
    assert_eq!(parse_tat(b"0"), Some(0));
    assert_eq!(parse_tat(b"9007199254740991"), Some(MAX_GCRA_TAT_MICROS));
    for invalid in [
        b"9007199254740992".as_slice(),
        b"",
        b"007",
        b"-5",
        b"1.5",
        b" 5",
        b"abc",
    ] {
        assert_eq!(parse_tat(invalid), None, "{invalid:?}");
    }
}

#[test]
fn keys_are_checked_against_the_cap_at_both_sides() {
    assert_eq!(check_key(&"k".repeat(MAX_GCRA_KEY_BYTES)), Ok(()));
    assert_eq!(check_key(""), Ok(()));
    assert_eq!(
        check_key(&"k".repeat(MAX_GCRA_KEY_BYTES + 1)),
        Err(GcraError::InvalidKey {
            len: MAX_GCRA_KEY_BYTES + 1,
            max: MAX_GCRA_KEY_BYTES
        })
    );
    // Bytes, not characters.
    let multibyte = "é".repeat(MAX_GCRA_KEY_BYTES / 2) + "x";
    assert_eq!(multibyte.len(), MAX_GCRA_KEY_BYTES + 1);
    assert!(matches!(
        check_key(&multibyte),
        Err(GcraError::InvalidKey { .. })
    ));
}

/// Replays the algorithm against its definition: over any window, at most `B + t/T`
/// admissions, and a saturated bucket admits exactly one per period.
#[test]
fn the_burst_and_rate_bound_holds_over_every_interval() {
    for (period, burst) in [(10, 1), (10, 3), (7, 5), (1, 2)] {
        let limit = limit(period, burst);
        let mut tat = None;
        let mut admitted = Vec::new();
        for now in 0..400_u64 {
            for _ in 0..3 {
                let step = step(tat, 1_000 + now, limit).unwrap();
                match (step.decision, step.new_tat) {
                    (GcraDecision::Allowed { .. }, Some(new_tat)) => {
                        tat = Some(new_tat);
                        admitted.push(now);
                    }
                    (GcraDecision::Limited { retry_after }, None) => {
                        assert!(retry_after > Duration::ZERO);
                    }
                    other => panic!("{other:?}"),
                }
            }
        }
        for (index, start) in admitted.iter().enumerate() {
            for (offset, end) in admitted[index..].iter().enumerate() {
                let count = u64::try_from(offset).unwrap() + 1;
                assert!(
                    count <= u64::from(burst) + (end - start) / period,
                    "period {period}, burst {burst}"
                );
            }
        }
        assert_eq!(
            u64::try_from(admitted.len()).unwrap(),
            u64::from(burst) + 399 / period
        );
    }
}

#[test]
fn remaining_counts_down_and_retry_after_is_exact() {
    let limit = limit(1_000, 3);
    let mut tat = None;
    for expected in [2, 1, 0] {
        let step = step(tat, 5_000, limit).unwrap();
        assert_eq!(
            step.decision,
            GcraDecision::Allowed {
                remaining: expected
            }
        );
        tat = step.new_tat;
    }
    let limited = step(tat, 5_000, limit).unwrap();
    assert_eq!(
        limited.decision,
        GcraDecision::Limited {
            retry_after: Duration::from_millis(1)
        }
    );
    assert_eq!(limited.new_tat, None);
    assert_eq!(
        step(tat, 5_999, limit).unwrap().decision,
        GcraDecision::Limited {
            retry_after: Duration::from_micros(1)
        }
    );
    assert_eq!(
        step(tat, 6_000, limit).unwrap().decision,
        GcraDecision::Allowed { remaining: 0 }
    );
}

#[test]
fn early_times_and_the_top_of_the_range_are_exact() {
    let limit = limit(1_000, 5);
    let first = step(None, 0, limit).unwrap();
    assert_eq!(first.decision, GcraDecision::Allowed { remaining: 4 });
    assert_eq!(first.new_tat, Some(1_000));
    // The largest stored TAT is limited, never refused: a limited attempt computes no new TAT.
    // The hint is clamped to one period, however far ahead the stored TAT is.
    assert_eq!(
        step(Some(MAX_GCRA_TAT_MICROS), 0, limit),
        Some(GcraStep {
            decision: GcraDecision::Limited {
                retry_after: Duration::from_millis(1)
            },
            new_tat: None
        })
    );
    // The largest span from the latest time stays exact.
    let widest = GcraLimit::new(MAX_GCRA_SPAN, NonZeroU32::MIN).unwrap();
    assert!(step(None, MAX_GCRA_NOW_MICROS, widest).is_some());
}

/// Review regression (round 5): at the top of the time range with the widest span, a limited
/// attempt is limited, not "corrupt": the limit is checked before the next TAT is computed.
#[test]
fn a_limited_attempt_at_the_top_of_the_range_is_limited() {
    let widest = GcraLimit::new(MAX_GCRA_SPAN, NonZeroU32::MIN).unwrap();
    let now = MAX_GCRA_NOW_MICROS;
    let first = step(None, now, widest).unwrap();
    assert_eq!(first.decision, GcraDecision::Allowed { remaining: 0 });
    let second = step(first.new_tat, now, widest).unwrap();
    assert_eq!(
        second.decision,
        GcraDecision::Limited {
            retry_after: MAX_GCRA_SPAN
        }
    );
    assert_eq!(second.new_tat, None);
}

/// The wall clock steps back an hour after a burst (#219): the bucket keeps refusing, nothing is
/// recorded, the hint stays one period, and admission resumes once the clock is back past the TAT.
#[test]
fn a_clock_stepping_backwards_limits_with_a_hint_of_at_most_one_period() {
    let (store, _) = store(4);
    let limit = limit(1_000_000, 2);
    let clock = manual_clock(T0);
    for remaining in [1, 0] {
        assert_eq!(
            store.acquire("k", limit, &clock),
            Ok(GcraDecision::Allowed { remaining })
        );
    }
    clock.advance(chrono::TimeDelta::hours(-1));
    for _ in 0..3 {
        assert_eq!(
            store.acquire("k", limit, &clock),
            Ok(GcraDecision::Limited {
                retry_after: Duration::from_secs(1)
            })
        );
    }
    // The TAT is T0 + 2 s and the tolerance one period, so the next attempt is due at T0 + 1 s.
    clock.set(at_micros(T0 + 1_000_000 - 1));
    assert_eq!(
        store.acquire("k", limit, &clock),
        Ok(GcraDecision::Limited {
            retry_after: Duration::from_micros(1)
        })
    );
    clock.set(at_micros(T0 + 1_000_000));
    assert_eq!(
        store.acquire("k", limit, &clock),
        Ok(GcraDecision::Allowed { remaining: 0 })
    );
}

/// A manual clock reading `micros` since the Unix epoch.
pub(crate) fn manual_clock(micros: u64) -> ManualClock {
    ManualClock::new(at_micros(micros))
}

/// `micros` since the Unix epoch.
pub(crate) fn at_micros(micros: u64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(i64::try_from(micros).unwrap()).unwrap()
}

/// Counts events per kind.
#[derive(Default)]
pub(crate) struct CountingRecorder {
    /// The GCRA events, in order.
    pub(crate) events: std::sync::Mutex<Vec<crate::GcraEvent>>,
    /// Every other cache event, in order.
    pub(crate) others: std::sync::Mutex<Vec<crate::CacheEvent>>,
}

impl crate::CacheMetricsRecorder for CountingRecorder {
    fn record(&self, event: crate::CacheEvent) {
        match event {
            crate::CacheEvent::Gcra(event) => self.events.lock().unwrap().push(event),
            other => self.others.lock().unwrap().push(other),
        }
    }
}

const T0: u64 = 1_800_000_000_000_000;

fn store(capacity: usize) -> (GcraStore, Arc<CountingRecorder>) {
    let recorder = Arc::new(CountingRecorder::default());
    (
        GcraStore::new(
            NonZeroUsize::new(capacity).unwrap(),
            GcraSource::Backend,
            crate::CacheMetrics::new(recorder.clone()),
        ),
        recorder,
    )
}

#[test]
fn a_bucket_expires_exactly_at_its_tat() {
    let (store, _) = store(1);
    let clock = manual_clock(T0);
    let limit = limit(1_000, 1);
    assert_eq!(
        store.acquire("a", limit, &clock),
        Ok(GcraDecision::Allowed { remaining: 0 })
    );
    // TAT = T0 + 1000. One before: still live, so the full map refuses a new key.
    clock.set(at_micros(T0 + 999));
    assert_eq!(
        store.acquire("b", limit, &clock),
        Ok(GcraDecision::Refused {
            reason: GcraRefusal::CapacityExhausted
        })
    );
    // Exactly at the TAT: expired, its slot is free.
    clock.set(at_micros(T0 + 1_000));
    assert_eq!(
        store.acquire("b", limit, &clock),
        Ok(GcraDecision::Allowed { remaining: 0 })
    );
    assert_eq!(store.len_for_tests(), (1, 1));
    // And `a`, now gone, starts fresh only when there is room again.
    clock.set(at_micros(T0 + 2_001));
    assert_eq!(
        store.acquire("a", limit, &clock),
        Ok(GcraDecision::Allowed { remaining: 0 })
    );
}

#[test]
fn the_map_holds_exactly_its_capacity() {
    let (store, recorder) = store(3);
    let clock = manual_clock(T0);
    let limit = limit(60_000_000, 1);
    for key in ["a", "b", "c"] {
        assert!(matches!(
            store.acquire(key, limit, &clock),
            Ok(GcraDecision::Allowed { .. })
        ));
    }
    assert_eq!(store.len_for_tests(), (3, 3));
    // cap + 1: refused, logged without the key, counted.
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let refused = logs.capture(|| store.acquire("secret-key-d", limit, &clock));
    assert_eq!(
        refused,
        Ok(GcraDecision::Refused {
            reason: GcraRefusal::CapacityExhausted
        })
    );
    let text = logs.text();
    assert!(text.contains("WARN") && text.contains("full"), "{text}");
    assert!(!text.contains("secret-key-d"), "{text}");
    assert_eq!(
        *recorder.events.lock().unwrap(),
        [crate::GcraEvent::CapacityExhausted {
            source: GcraSource::Backend
        }]
    );
    // Existing buckets keep deciding when full.
    assert!(matches!(
        store.acquire("a", limit, &clock),
        Ok(GcraDecision::Limited { .. })
    ));
    assert_eq!(store.len_for_tests(), (3, 3));
}

/// A client driving refusals with unique keys gets one WARN per run of refusals: the repeats are
/// DEBUG, and the first new bucket that fits again is INFO.
#[test]
fn a_full_map_warns_once_per_run_of_refusals() {
    use aster_forge_logging::Level;

    let (store, _) = store(1);
    let clock = manual_clock(T0);
    let limit = limit(1_000, 1);
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    logs.capture(|| {
        assert!(store.acquire("a", limit, &clock).is_ok());
        for key in ["b", "c", "d"] {
            assert!(store.acquire(key, limit, &clock).is_ok());
        }
        // `a` expires: a new bucket fits again, then the map is full once more.
        clock.set(at_micros(T0 + 1_000));
        assert!(store.acquire("e", limit, &clock).is_ok());
        assert!(store.acquire("f", limit, &clock).is_ok());
    });
    let levels: Vec<_> = logs.events().iter().map(|event| event.level).collect();
    assert_eq!(
        levels,
        [
            Level::Warn,
            Level::Debug,
            Level::Debug,
            Level::Info,
            Level::Warn
        ],
        "{}",
        logs.text()
    );
    assert!(
        logs.events()
            .iter()
            .all(|event| event.field("source") == Some("backend")),
        "{}",
        logs.text()
    );
}

#[test]
fn a_full_map_frees_exactly_the_expired_slots_in_expiry_order() {
    let (store, _) = store(3);
    let clock = manual_clock(T0);
    // Expiries at T0+100, T0+200, T0+300.
    for (key, period) in [("a", 100), ("b", 200), ("c", 300)] {
        assert!(matches!(
            store.acquire(key, limit(period, 1), &clock),
            Ok(GcraDecision::Allowed { .. })
        ));
    }
    let long = limit(1_000_000, 1);
    clock.set(at_micros(T0 + 200));
    // `a` and `b` have expired; two new buckets fit, a third does not.
    assert!(matches!(
        store.acquire("d", long, &clock),
        Ok(GcraDecision::Allowed { .. })
    ));
    assert!(matches!(
        store.acquire("e", long, &clock),
        Ok(GcraDecision::Allowed { .. })
    ));
    assert_eq!(
        store.acquire("f", long, &clock),
        Ok(GcraDecision::Refused {
            reason: GcraRefusal::CapacityExhausted
        })
    );
    // `c` (expiring at T0+300) is still there and still spent.
    assert!(matches!(
        store.acquire("c", limit(300, 1), &clock),
        Ok(GcraDecision::Limited { .. })
    ));
    assert_eq!(store.len_for_tests(), (3, 3));
}

#[test]
fn over_long_keys_and_out_of_range_clocks_change_nothing() {
    let (store, _) = store(4);
    let limit = limit(1_000, 1);
    let clock = manual_clock(T0);
    assert!(store.acquire(&"k".repeat(512), limit, &clock).is_ok());
    assert_eq!(
        store.acquire(&"k".repeat(513), limit, &clock),
        Err(GcraError::InvalidKey { len: 513, max: 512 })
    );
    let late = manual_clock(MAX_GCRA_NOW_MICROS + 1);
    assert_eq!(
        store.acquire("x", limit, &late),
        Err(GcraError::ClockOutOfRange)
    );
    assert_eq!(store.len_for_tests(), (1, 1));
}

/// The clock is read while the store's lock is held, never before the wait for it.
#[test]
fn the_clock_is_read_after_the_lock_is_taken() {
    struct ProbingClock {
        store: std::sync::OnceLock<Arc<GcraStore>>,
        read_under_lock: AtomicUsize,
    }
    impl TimeSource for ProbingClock {
        fn now(&self) -> DateTime<Utc> {
            if self
                .store
                .get()
                .is_some_and(|store| store.lock_is_held_for_tests())
            {
                self.read_under_lock.fetch_add(1, Ordering::SeqCst);
            }
            at_micros(T0)
        }
    }
    let (store, _) = store(4);
    let store = Arc::new(store);
    let clock = ProbingClock {
        store: std::sync::OnceLock::new(),
        read_under_lock: AtomicUsize::new(0),
    };
    let _ = clock.store.set(Arc::clone(&store));
    store.acquire("a", limit(1_000, 1), &clock).unwrap();
    assert_eq!(clock.read_under_lock.load(Ordering::SeqCst), 1);
}

/// `M` threads racing on one bucket of `B` admit exactly `B`, each seeing a distinct remaining
/// count.
#[test]
fn concurrent_acquisitions_admit_exactly_the_burst() {
    for burst in [1_u32, 5, 47] {
        let (store, _) = store(8);
        let store = Arc::new(store);
        let clock = Arc::new(manual_clock(T0));
        let barrier = Arc::new(std::sync::Barrier::new(48));
        let limit = limit(60_000_000, burst);
        let threads: Vec<_> = (0..48)
            .map(|_| {
                let (store, clock, barrier) =
                    (Arc::clone(&store), Arc::clone(&clock), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    store.acquire("race", limit, &*clock).unwrap()
                })
            })
            .collect();
        let mut admitted: Vec<u32> = threads
            .into_iter()
            .filter_map(|thread| match thread.join().unwrap() {
                GcraDecision::Allowed { remaining } => Some(remaining),
                GcraDecision::Limited { retry_after } => {
                    assert_eq!(retry_after, Duration::from_mins(1));
                    None
                }
                GcraDecision::Refused { reason } => panic!("refused: {reason:?}"),
            })
            .collect();
        admitted.sort_unstable();
        assert_eq!(admitted, (0..burst).collect::<Vec<_>>(), "burst {burst}");
    }
}

#[test]
fn the_documented_default_capacity_matches_the_constant() {
    // The trait docs, the crate docs page and the CHANGELOG state this number.
    assert_eq!(DEFAULT_GCRA_BUCKET_CAPACITY.get(), 262_144);
}
