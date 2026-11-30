//! Redis test container contracts: the shared container is reused across starts, and a
//! dedicated container keeps its endpoint across an explicit stop and restart.
#![cfg(feature = "redis")]

use aster_forge_test::redis::{DedicatedRedisTestContainer, RedisTestContainer};
use aster_forge_test::suite::TestContainerSuite;

async fn ping(url: &str) -> String {
    let client = redis::Client::open(url).unwrap();
    let mut connection = client.get_multiplexed_async_connection().await.unwrap();
    redis::cmd("PING")
        .query_async(&mut connection)
        .await
        .unwrap()
}

#[tokio::test]
async fn suites_of_one_checkout_share_the_redis_container() {
    let first = RedisTestContainer::start(&TestContainerSuite::new("forge-test-redis-a")).await;
    let second = RedisTestContainer::start(&TestContainerSuite::new("forge-test-redis-b")).await;
    assert_eq!(first.url(), second.url());
    assert_eq!(ping(second.url()).await, "PONG");
}

#[tokio::test]
async fn dedicated_redis_restarts_on_the_same_port() {
    let redis = DedicatedRedisTestContainer::start().await;
    let endpoint = redis.url().to_owned();
    assert_eq!(ping(&endpoint).await, "PONG");

    redis.stop().await;
    redis.restart().await;
    assert_eq!(redis.url(), endpoint);
    assert_eq!(ping(redis.url()).await, "PONG");
}
