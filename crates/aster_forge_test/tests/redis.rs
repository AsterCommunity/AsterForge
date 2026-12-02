//! Shared Redis service contracts: per-test namespaces isolate keys and pub/sub channels and are
//! cleaned on drop or explicitly; the server evicts instead of accumulating; dedicated containers
//! keep their endpoint across a stop and restart.
#![cfg(feature = "redis")]

use std::time::Duration;

use aster_forge_test::redis::{
    IsolatedRedisTestContainer, REDIS_TEST_MAXMEMORY, REDIS_TEST_MAXMEMORY_POLICY, redis,
    service_spec,
};
use redis::AsyncCommands;

async fn connection(url: &str) -> redis::aio::MultiplexedConnection {
    redis::Client::open(url)
        .expect("client")
        .get_multiplexed_async_connection()
        .await
        .expect("connection")
}

async fn exists(url: &str, key: &str) -> bool {
    connection(url).await.exists(key).await.expect("EXISTS")
}

#[tokio::test]
async fn namespaces_isolate_keys_and_clean_only_their_own() {
    let service = redis().await;
    let first = service.namespace();
    let second = service.namespace();
    assert_ne!(first.prefix(), second.prefix());
    assert!(first.key("a").starts_with(first.prefix()));
    assert_eq!(first.name(), first.prefix().trim_end_matches(':'));

    let mut redis = connection(service.url()).await;
    for index in 0..1_200 {
        let _: () = redis
            .set(first.key(&format!("k{index}")), 1)
            .await
            .expect("SET");
    }
    let _: () = redis.set(second.key("k0"), 2).await.expect("SET");
    let outside = format!("forge-test-outside-{}", uuid_like());
    let _: () = redis.set(&outside, 3).await.expect("SET");

    // More keys than one SCAN page: the cleanup walks the whole cursor.
    let first_key = first.key("k0");
    assert_eq!(first.cleanup().await, 1_200);
    assert!(!exists(service.url(), &first_key).await);
    assert!(
        exists(service.url(), &second.key("k0")).await,
        "other namespace untouched"
    );
    assert!(
        exists(service.url(), &outside).await,
        "keys outside namespaces untouched"
    );

    let second_key = second.key("k0");
    drop(second);
    assert!(
        !exists(service.url(), &second_key).await,
        "drop cleans the namespace"
    );
    let _: () = redis.del(&outside).await.expect("DEL");
}

#[tokio::test(flavor = "current_thread")]
async fn namespace_drop_completes_inside_a_current_thread_runtime() {
    let service = redis().await;
    let namespace = service.namespace();
    let key = namespace.key("value");
    let _: () = connection(service.url())
        .await
        .set(&key, 1)
        .await
        .expect("SET");
    drop(namespace);
    assert!(!exists(service.url(), &key).await);
}

#[tokio::test]
async fn namespaced_pubsub_channels_do_not_cross() {
    let service = redis().await;
    let first = service.namespace();
    let second = service.namespace();
    let client = redis::Client::open(service.url()).expect("client");
    let mut subscriber = client.get_async_pubsub().await.expect("pubsub");
    subscriber
        .subscribe(first.channel("events"))
        .await
        .expect("SUBSCRIBE");
    let mut publisher = connection(service.url()).await;
    let _: () = publisher
        .publish(second.channel("events"), "for second")
        .await
        .expect("PUBLISH");
    let _: () = publisher
        .publish(first.channel("events"), "for first")
        .await
        .expect("PUBLISH");
    let mut messages = subscriber.on_message();
    let message = tokio::time::timeout(Duration::from_secs(5), futures_next(&mut messages))
        .await
        .expect("a message arrives")
        .expect("stream open");
    let payload: String = message.get_payload().expect("payload");
    assert_eq!(
        payload, "for first",
        "only the subscribed namespace's message arrives"
    );
}

/// Commands that would wipe or block the shared server for every test are refused server-side
/// (the complete ACL is checked on a dedicated server in the crate's unit tests).
#[tokio::test]
async fn the_shared_server_refuses_flush_and_keys() {
    let service = redis().await;
    let mut redis = connection(service.url()).await;
    for command in [
        redis::cmd("FLUSHALL"),
        redis::cmd("FLUSHDB"),
        redis::Cmd::new().arg("KEYS").arg("*").to_owned(),
    ] {
        let error = command
            .query_async::<redis::Value>(&mut redis)
            .await
            .expect_err("refused");
        assert!(
            error.to_string().to_ascii_uppercase().contains("NOPERM"),
            "{error}"
        );
    }
    let scanned: (u64, Vec<String>) = redis::cmd("SCAN")
        .arg(0)
        .arg("MATCH")
        .arg("t_none_*")
        .query_async(&mut redis)
        .await
        .expect("SCAN stays allowed");
    assert_eq!(scanned.1, Vec::<String>::new());
}

#[tokio::test]
async fn the_shared_server_evicts_instead_of_accumulating() {
    redis().await;
    // `CONFIG` is refused to tests, so read the server's command line instead.
    let inspect = aster_forge_test::docker::docker()
        .await
        .inspect_container(&service_spec().container_name(), None)
        .await
        .expect("inspect the shared Redis container");
    let cmd = inspect
        .config
        .and_then(|config| config.cmd)
        .expect("command line");
    let setting = |name: &str| {
        cmd.iter()
            .position(|part| part == name)
            .and_then(|index| cmd.get(index + 1))
            .cloned()
    };
    assert_eq!(
        setting("--maxmemory-policy").as_deref(),
        Some(REDIS_TEST_MAXMEMORY_POLICY)
    );
    assert_eq!(
        setting("--maxmemory").as_deref(),
        Some(REDIS_TEST_MAXMEMORY)
    );
}

#[tokio::test]
async fn a_dedicated_container_keeps_its_endpoint_across_stop_and_restart() {
    let redis = IsolatedRedisTestContainer::start().await;
    let url = redis.url().to_owned();
    redis.stop().await;
    assert!(
        redis::Client::open(url.as_str())
            .expect("client")
            .get_multiplexed_async_connection()
            .await
            .is_err()
    );
    redis.restart().await;
    assert_eq!(redis.url(), url);
    let pong: String = redis::cmd("PING")
        .query_async(&mut connection(&url).await)
        .await
        .expect("PING");
    assert_eq!(pong, "PONG");
}

fn uuid_like() -> String {
    format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    )
}

async fn futures_next<S: futures::Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    use futures::StreamExt;
    stream.next().await
}
