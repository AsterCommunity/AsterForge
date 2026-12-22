---
title: "aster_forge_events"
---

> API 参考：[docs.rs/aster_forge_events](https://docs.rs/aster_forge_events)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_events` 提供产品无关的 transient event bus、transport 和 subscription runtime。它负责进程内 broadcast、可选共享 transport 的组合、单次 subscription 抽象、断线重连、指数退避、jitter、shutdown cancellation、连接状态观测，以及可选的 Redis Pub/Sub transport；产品负责 payload schema、namespace、origin/self-echo 过滤和权限语义。

## Cargo feature

默认不启用 transport，也不编译 TLS。

- `redis`：启用 `RedisEventBus`。客户端经 [`aster_forge_redis`](/crates/aster_forge_redis/) 构造。没有 TLS 后端时，
  `rediss://` 在构造时返回 `RedisEventBusError::Open(RedisClientError::Tls(TlsNotCompiled))`。
- `redis-rustls`（默认）：`redis` 开启时给 `aster_forge_redis` 选 `rustls-aws-lc-rs`。

默认 feature `redis-rustls` 在 Redis 开启时选 rustls（aws-lc-rs）：它是弱依赖 feature `aster_forge_redis?/rustls-aws-lc-rs`，不开 Redis 就不编译 TLS（#386，[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/) 2026-12-08 修订）。保留默认 feature 的产品不需要 `aster_forge_redis` 依赖就能用 `rediss://`；Cargo 合并 feature 后，cache、events、config 共用 `aster_forge_redis` 上的这一个选择。要 native-tls 或不要 TLS 的产品在用到的这几个 crate 上都写 `default-features = false`，再在 [`aster_forge_redis`](/crates/aster_forge_redis/) 上选；保留默认又选 native-tls 会得到 `aster_forge_redis` 两个后端同开的编译错误。

`RedisEventBusError` 的 `Display` 是固定文本（#307）：`Open(RedisClientError)` 是构造失败；`Publish(RedisDriverError)`、`Subscribe(RedisDriverError)` 是连接或命令失败，source 是 `aster_forge_redis::RedisDriverError`，只打印 kind 和错误码，不带 URL、密码或 Redis 回复。要判断 Redis 是否不可达，用 `RedisDriverError::is_unavailable()`，不要解析文本；`StreamEnded` 没有 source。


```toml
aster_forge_events = { git = "https://github.com/AsterCommunity/AsterForge", features = ["redis"] }
```

## 使用边界

`TransientEventBus<T, R>` 默认提供本地 broadcast，并可组合一个产品选择的共享 transport：

```rust
let bus = TransientEventBus::<ProductEvent, RedisEventBus>::from_optional_transport(
    1024,
    redis_bus,
);
let mut local_events = bus.subscribe();
bus.publish_local(event)?;
```

Forge 不编码 `ProductEvent`，也不自动把本地事件转发到远端。产品在发布时编码远端 payload，在订阅 callback 中完成解码、origin 过滤后调用 `publish_local()`。因此单进程和测试始终复用同一个本地入口，远端 transport 关闭时不需要平行的 sender 字段。

```rust
// topic 是产品命名空间下的反向域名，用 `ReverseDns::join` 命名。
// endpoint: aster_forge_utils::url::CredentialedUrl，来自产品配置；第二个参数是它的配置键。
let bus = RedisEventBus::open(&config.endpoint, "config_sync.endpoint", PRODUCT_NAMESPACE.join("events")?)?;
bus.publish(payload).await?;
bus.run_subscription("my_product_events", shutdown, Some(&observer), |payload| async move {
    // 产品层解码、校验 namespace/origin，并写入自己的本地 broadcast。
}).await;
```

部署配置把原始凭据与 endpoint 分开提供时，endpoint 用结构化变体，入口不变：

```rust
let endpoint = CredentialedUrl::Credentials {
    base_url: "redis://cache.example:6379/0".to_owned(),
    username: redis_username,
    password: redis_password,
};
let bus = RedisEventBus::open(&endpoint, "events.endpoint", PRODUCT_NAMESPACE.join("events")?)?;
```

**发布连接与重复事件（#449）。** 同一个 bus（含它的 clone）的所有 `publish` 共用一个连接，首次发布时建立。在这个连接上发布失败时（空闲时被 Redis 关闭、Redis 重启、对端不再应答），bus 换一个新连接把同一个 payload 再发一次，新连接上的结果就是最终结果。如果第一次其实已经送达，订阅方会收到两次，所以**订阅回调必须能容忍重复事件**（重新加载、失效缓存、刷新都可以；按事件累加计数不行）。重发的事件还可能晚于更新的事件到达，所以回调应当重新读取当前状态，不要用事件内容覆盖状态。没连上的订阅方仍然收不到：Pub/Sub 不保存事件。

这个连接建立 30 秒后会被换掉：故障转移或 DNS/VIP 切换之后，旧连接可能还连着已降级为 replica 的旧 primary，它照样接受 `PUBLISH` 并返回成功，但新 primary 的订阅方收不到。所以切换后最多 30 秒内，`publish` 返回 `Ok` 的事件仍可能丢失。在这个连接上失败或被取消的发布也会丢弃它。

**Channel 与隔离。** topic 是 `ReverseDns`，不接受字符串。bus 在 `bus.channel()` 返回的 Redis channel 上发布和订阅：topic 的各段用 `:` 连接，再加 endpoint 的逻辑库号 `:db<N>`（`com.astercosm.drive.config_reload` 在 2 号库是 `com:astercosm:drive:config_reload:db2`）。endpoint 选了负数库号（`redis://host/-1`、`?db=-1`）时，构造 bus 就返回 `RedisEventBusError::NegativeDatabase`（`from_client` 因此返回 `Result`）。反向域名不含 `:`，所以最后一段总是库号，映射是单射。原因：Redis Pub/Sub 不按库号隔离（`PUBLISH` 发给服务器上所有订阅了这个 channel 的连接，不管它们 `SELECT` 了哪个库），而 key 是按库隔离的；把库号放进 channel 后，共用一台 Redis、用不同库号的两个部署，事件和缓存一样互不影响，部署的隔离设置只有 endpoint URL 一个。不支持 Redis Cluster：Forge 没有启用 redis-rs 的 cluster 客户端。产品的其他 Pub/Sub topic 也这样命名（例如 `PRODUCT_NAMESPACE.join("storage_events")`），不要自己拼 channel。

`open()` 是唯一的 endpoint 入口（#626 合并了 `from_url()` 和 `from_credentials()`）：base URL 不能含 userinfo，凭据经 `CredentialedUrl::resolve` 编码，transport 内没有第二套 percent-encoding 表；空白 endpoint 返回写出配置键的 `RedisEventBusError::Open`。`from_client()` 继续用于调用方已经创建 client 的场景，并在构造时经 `aster_forge_redis::validate_client_tls` 做与 `open()` 相同的 TLS fail-fast：没有 Redis TLS 后端而 client 地址是 TLS 时返回 `Open(RedisClientError::Tls)`，不等到首次连接。

需要接入其他 transport 或 typed notifier 时，实现 `EventSubscriptionSource`，再消费共享 supervisor 发出的顺序 update：

```rust
let (updates_tx, mut updates_rx) = tokio::sync::mpsc::channel(1);
let supervisor = supervise_event_subscription(
    "my_product_events",
    source,
    EventReconnectPolicy::default(),
    shutdown.clone(),
    updates_tx,
);
tokio::pin!(supervisor);

// 顺序处理 Connection(Connected/Recovered) 和 Item(payload)。
```

`aster_forge_config` 的 Redis config-sync 已复用这套 runtime。它在 `Connected` / `Recovered` update 后执行权威数据库 reconcile，再处理后续 typed reload item；`aster_forge_events` 不理解配置 key 或数据库。

- Forge 不定义产品事件类型，不解析 workspace、user、team、storage 或 task 语义。
- `TransientEventBus` 的本地 broadcast 默认可用，不依赖 `redis` feature；容量为零时按最小容量 1 创建。
- Redis Pub/Sub 只承载瞬时刷新提示，不提供历史 replay 或 exactly-once。
- 订阅断线、stream 结束和连接失败都会进入带 jitter 的有界重连。
- 第一个参数是订阅的静态 `snake_case` 名字：supervisor 运行在 INFO 级 span `event_subscription`（字段 `subscription`）里。一次故障只记一条 WARN（第一次失败的 subscribe 或 receive），之后的重连失败记 DEBUG，恢复的那次订阅记 INFO `event subscription recovered`；订阅源的错误用 `EscapedChain` 转义记录。Redis 收到不是 UTF-8 的 payload 时只记 `error_kind = "payload_not_utf8"`，不记 redis-rs 会引用 payload 的错误文本。
- `EventConnectionState` 提供 `connected`、`disconnected`、`reconnecting`、`recovered` 低基数观测。
- `EventReconnectPolicy`、`EventSubscriptionSource`、`EventSubscriptionUpdate` 和 `supervise_event_subscription()` 与具体 broker 无关。
- malformed 产品 payload 由产品 callback 记录并跳过，不能终止 transport worker。
- `run_subscription` 的 payload 回调在 panic 隔离下运行（与连接 observer 同款，#903）：回调函数本身或它返回的 future 里 panic 都不结束订阅，第一次 panic 记固定 WARN（`reason = "payload_handler_panicked"`，不记 panic payload）、重复记 DEBUG、之后首次成功处理记 INFO，后续 payload 继续投递。

## 测试

crate 测试覆盖退避边界、channel 的推导与单射、同一台 Redis 上不同库号的 bus 互相听不到而同库可以、真实 Redis 投递、原始保留字符密码、运行中断线恢复、
恢复后继续投递，以及 backoff 期间 shutdown。
