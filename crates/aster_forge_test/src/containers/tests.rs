use super::{
    ContainerSpec, FINGERPRINT_LABEL, LABEL_SCHEMA, OWNER_NONCE_LABEL, OWNER_PID_LABEL,
    OWNER_SCOPE_LABEL, OwnerIdentity, SCHEMA_LABEL, SERVICE_LABEL, docker_host_is_local,
    is_past_ttl, is_stale, owner_is_gone, probe_within, suffix,
};
use std::collections::HashMap;
use std::time::Duration;

fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn ttl_boundary_is_inclusive_and_rejects_future_or_overflowing_timestamps() {
    let ttl = Duration::from_hours(1);
    assert!(
        !is_past_ttl(1_000, 1_000 + 3_599, ttl),
        "one second before the TTL"
    );
    assert!(is_past_ttl(1_000, 1_000 + 3_600, ttl), "exactly at the TTL");
    assert!(
        is_past_ttl(1_000, 1_000 + 3_601, ttl),
        "one second after the TTL"
    );
    assert!(
        is_past_ttl(1_000, 1_000, Duration::ZERO),
        "zero TTL reclaims at once"
    );
    assert!(
        !is_past_ttl(2_000, 1_000, Duration::ZERO),
        "creation in the future"
    );
    assert!(
        !is_past_ttl(i64::MIN, i64::MAX, ttl),
        "age overflow is never past the TTL"
    );
    assert!(
        !is_past_ttl(1, i64::MAX, Duration::MAX),
        "a TTL beyond i64 saturates instead of wrapping"
    );
}

#[test]
fn only_outdated_schema_or_own_service_fingerprint_is_stale() {
    let current = labels(&[
        (SCHEMA_LABEL, LABEL_SCHEMA),
        (SERVICE_LABEL, "redis"),
        (FINGERPRINT_LABEL, "fp-now"),
    ]);
    assert!(!is_stale(&current, "redis", "fp-now"));

    let mut outdated = current.clone();
    outdated.insert(FINGERPRINT_LABEL.to_owned(), "fp-old".to_owned());
    assert!(is_stale(&outdated, "redis", "fp-now"));
    // Another service's fingerprint is unknown to this caller, so it is left alone.
    assert!(!is_stale(&outdated, "postgres", "fp-pg"));

    let mut old_schema = current;
    old_schema.insert(SCHEMA_LABEL.to_owned(), "0".to_owned());
    assert!(is_stale(&old_schema, "postgres", "fp-pg"));
    assert!(is_stale(&HashMap::new(), "redis", "fp-now"));
}

#[test]
fn owner_is_gone_only_with_proof() {
    let me = OwnerIdentity {
        scope: Some("host-a/pid:[1]".to_owned()),
        pid: 100,
        nonce: "nonce-a".to_owned(),
    };
    let owner = |host: &str, pid: &str, nonce: &str| {
        labels(&[
            (SCHEMA_LABEL, LABEL_SCHEMA),
            (OWNER_SCOPE_LABEL, host),
            (OWNER_PID_LABEL, pid),
            (OWNER_NONCE_LABEL, nonce),
        ])
    };
    let alive = |_| true;
    let dead = |_| false;

    assert!(owner_is_gone(
        &owner("host-a/pid:[1]", "200", "x"),
        &me,
        dead
    ));
    assert!(!owner_is_gone(
        &owner("host-a/pid:[1]", "200", "x"),
        &me,
        alive
    ));
    // Our own pid under another nonce is a previous process whose pid was reused.
    assert!(owner_is_gone(
        &owner("host-a/pid:[1]", "100", "nonce-old"),
        &me,
        alive
    ));
    assert!(!owner_is_gone(
        &owner("host-a/pid:[1]", "100", "nonce-a"),
        &me,
        dead
    ));
    // Owners on another host, unparseable or partial labels, and other schemas are never judged.
    assert!(!owner_is_gone(
        &owner("host-b/pid:[1]", "200", "x"),
        &me,
        dead
    ));
    assert!(!owner_is_gone(
        &owner("host-a/pid:[1]", "not-a-pid", "x"),
        &me,
        dead
    ));
    let mut partial = owner("host-a/pid:[1]", "200", "x");
    partial.remove(OWNER_NONCE_LABEL);
    assert!(!owner_is_gone(&partial, &me, dead));
    // Same host name in another PID namespace: its pids mean nothing here.
    assert!(!owner_is_gone(
        &owner("host-a/pid:[2]", "200", "x"),
        &me,
        dead
    ));
    // When this process cannot determine its own namespace, nothing is judged.
    let unknown = OwnerIdentity {
        scope: None,
        ..me.clone()
    };
    assert!(!owner_is_gone(
        &owner("unknown", "200", "x"),
        &unknown,
        dead
    ));
    let mut other_schema = owner("host-a/pid:[1]", "200", "x");
    other_schema.insert(SCHEMA_LABEL.to_owned(), "0".to_owned());
    assert!(!owner_is_gone(&other_schema, &me, dead));
}

#[test]
fn fingerprint_covers_every_configuration_input() {
    let base = || ContainerSpec {
        service: "redis",
        image: "redis",
        tag: "7-alpine",
        env: vec!["A=1".to_owned()],
        cmd: vec!["redis-server".to_owned()],
        ports: &[6379],
        shm_size: None,
    };
    let fingerprint = base().fingerprint();
    assert_eq!(fingerprint, base().fingerprint());
    assert_eq!(fingerprint.len(), 32);
    let variants = [
        ContainerSpec {
            image: "valkey",
            ..base()
        },
        ContainerSpec { tag: "8", ..base() },
        ContainerSpec {
            env: vec!["A=2".to_owned()],
            ..base()
        },
        ContainerSpec {
            cmd: Vec::new(),
            ..base()
        },
        ContainerSpec {
            ports: &[6380],
            ..base()
        },
        ContainerSpec {
            shm_size: Some(1),
            ..base()
        },
    ];
    for variant in variants {
        assert_ne!(variant.fingerprint(), fingerprint);
    }
}

#[cfg(any(feature = "redis", feature = "redis-native-tls"))]
mod docker;

#[tokio::test]
async fn probe_budget_is_a_hard_deadline_even_for_a_hanging_attempt() {
    let started = std::time::Instant::now();
    let passed = probe_within(Duration::from_millis(100), std::future::pending::<bool>).await;

    assert!(!passed);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a hanging attempt must not outlive the budget: {:?}",
        started.elapsed()
    );
    assert!(probe_within(Duration::from_millis(100), || async { true }).await);
}

#[test]
fn name_suffix_keeps_every_input_distinct() {
    // These collided when the sequence was XOR-ed into the clock value.
    assert_ne!(suffix(1, 1, 0), suffix(1, 131_073, 1));
    assert_ne!(suffix(1, 0, 1), suffix(1, 1, 0));
    assert_ne!(suffix(2, 0, 0), suffix(1, 0, 0));
}

#[test]
fn only_a_local_docker_host_is_accepted() {
    for local in [
        "unix:///var/run/docker.sock",
        "npipe:////./pipe/docker_engine",
        "tcp://127.0.0.1:2375",
        "tcp://localhost:2376",
        "http://[::1]:2375",
    ] {
        assert!(docker_host_is_local(local), "{local}");
    }
    for remote in [
        "tcp://10.0.0.5:2375",
        "tcp://docker.example.com:2376",
        "ssh://user@remote",
        "tcp://127.0.0.1.example.com:2375",
    ] {
        assert!(!docker_host_is_local(remote), "{remote}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_success_at_the_deadline_does_not_count() {
    let budget = Duration::from_millis(100);
    let passed = probe_within(budget, || async move {
        tokio::time::sleep(budget).await;
        true
    })
    .await;

    assert!(!passed);
}

#[cfg(target_os = "linux")]
#[test]
fn owner_scope_includes_the_pid_namespace_on_linux() {
    let scope = OwnerIdentity::current()
        .scope
        .expect("the PID namespace is readable on Linux");
    assert!(scope.contains("pid:["), "{scope}");
}
