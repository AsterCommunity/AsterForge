---
title: "aster_forge_metrics"
---

> API 参考：[docs.rs/aster_forge_metrics](https://docs.rs/aster_forge_metrics)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

Forge 拥有实例级指标内核、通用基础设施 schema、typed instruments、采样和导出机制。产品拥有业务指标、标签分类、配置来源、认证策略及错误映射。日志和 traces 不属于本次 metrics 接口。

## 适用场景与概念

用于需要隔离实例、限制高基数、为基础设施和产品指标统一选择导出后端的 Rust 服务。HTTP、数据库、任务等模块依赖 recorder trait；产品启动层持有 provider。每个 provider 独立管理 schema、系列、reader 和关闭状态，不安装全局 OpenTelemetry provider。

| 名称 | 在本实现中负责什么 |
| --- | --- |
| metric | 一个被观测的量，如请求数、当前活跃数、耗时分布 |
| OpenTelemetry / OTel | 指标 API、SDK 聚合和 resource 模型；并非另一套业务指标 |
| OTLP | 把聚合后的数据推送给 collector 的协议；本 crate 仅实现 metrics 的 HTTP/protobuf |
| Prometheus | 定期抓取 HTTP exposition，存储时间序列并运行 PromQL |
| Grafana | 查询 Prometheus 等数据源，展示 dashboard 与告警 |
| Tempo | 保存与查询 traces；本 crate 不产生或导出 traces |

一次业务记录进入同一个 OTel MeterProvider，Prometheus reader 和 OTLP reader 分别读取自己的累计聚合。启用双导出不需要在业务调用处双写。耗时 histogram 提供次数、总耗时和桶分布，可计算速率或分位数；它不能告诉你某个具体请求在哪一层耗时。后者需要单独接入 tracing 与上下文传播。

```text
HTTP / DB / auth / tasks / 产品事件
  -> InfrastructureMetricsRecorder / product_metrics! typed handles
  -> 实例 MetricsProvider（校验、系列预算、OTel SDK）
       -> Prometheus reader -> exposition adapter <- Prometheus <- Grafana
       -> periodic OTLP reader -> collector -> 指标存储 <- Grafana
```

## Cargo 与启用边界

`ObservabilityConfig` 是可复用的 Forge 配置段，实现了
`aster_forge_config::ValidatableConfig`。它负责环境、Prometheus/OTLP 开关、OTLP 限制和
basic-auth hash 的基础校验（启用的 `prometheus.basic_auth` 必须同时启用 Prometheus 端点，否则无论 OTLP 是否启用都会被拒绝）；产品通过 `MetricsIdentity` 创建 provider；其中 `profile_namespace` 的类型是
`aster_forge_utils::reverse_dns::ReverseDns`（如 `com.astercosm.drive`，产品传自己的 namespace 常量）：从配置反序列化时校验，`a.`、`..` 这类值会被拒绝，错误只说明违反的规则、不回显取值。抓取端点的认证执行由 `aster_forge_middleware` 的 `metrics-auth` feature 负责，本 crate 只提供 `MetricsBasicAuthConfig` 配置形状。需要额外产品规则时，
组合该配置段并在自己的 `ValidatableConfig` 实现中先调用 Forge 校验。

| Cargo feature | 编译能力 | 运行方式 |
| --- | --- | --- |
| 默认 | descriptors、typed instruments、Noop provider | builder 不添加 reader 时不采集 |
| `backend-prometheus` | Prometheus reader | 显式 `with_prometheus()` |
| `otlp` | OTLP HTTP/protobuf reader | 显式 `with_otlp(config)` |
| 两者 | 同一个 MeterProvider 的两个 reader | 同时添加，不重复业务埋点 |
| `allocator-metrics` | allocator 快照 | infrastructure updater 采样 |
| `runtime-health` | health report adapter | `recorder.record_health(scope, report)` |
| `cache` | `CacheClientMetrics`：实现 `aster_forge_cache::CacheMetricsRecorder`，注册 `aster.cache.*` instruments，记录 cache 的每一处运行时降级（#205） | `CacheMetrics::new(Arc::new(CacheClientMetrics::new(&provider)?))` 传给 cache 构造入口 |
| `db` | `DbClientMetrics`：实现 `aster_forge_db::DbMetricsRecorder`，注册 `db.client.*` instruments | `DbClientMetrics::new(&provider)?` 传给 `DatabaseConfig::opener().metrics(..)` |

feature 只提供能力，不初始化全局 provider，也不注册 HTTP 路由。配置和部署默认值由产品决定。

```toml
[dependencies]
aster_forge_metrics = { git = "https://github.com/AsterCommunity/AsterForge", features = ["backend-prometheus", "runtime-health"] }
```

## 最小接入

```rust
use aster_forge_metrics::{MetricsProvider, InfrastructureMetricsRecorder, MetricResult};

aster_forge_metrics::product_metrics! {
    pub struct ProductMetrics {
        bytes: counter("example.file", "transferred", "Observed bytes.", &["direction"]).with_unit("By"),
        active: gauge("file", "active", "Active transfers.", &["direction"]),
        duration: histogram_with_buckets("example.file", "duration", "Transfer duration.", &["outcome"], &[0.01, 0.1, 1.0, 10.0]).with_unit("s"),
    }
}

fn create() -> MetricResult<(MetricsProvider, InfrastructureMetricsRecorder, ProductMetrics)> {
    let provider = MetricsProvider::builder().with_prometheus()?.build()?;
    let shared = InfrastructureMetricsRecorder::new(provider.clone())?;
    let product = ProductMetrics::register(&provider)?;
    product.bytes.bind(&["ingress"]).inc(1024);
    Ok((provider, shared, product))
}
```

一个 metric set 先校验全部描述，再一次注册。重复名称、histogram 派生名称冲突、错误 kind、重复/非法 label、非法 unit/buckets 和资源超限返回 `MetricError`，失败不留下半套 schema。handles 直接绑定创建它们的实例；没有通过名称查全局 registry 的记录路径。

记录只有 `bind(labels)` 一个入口：它解析（或创建）一次 series 并返回绑定句柄（`BoundCounter` 等），之后在句柄上调用 `inc`/`set`/`add`/`observe` 或 `try_*`。`bind` 本身不失败；标签错误（`InvalidLabels`）、系列预算（`SeriesLimit`）、整数标签解析失败或 provider 已关闭（`Closed`）保存在句柄里：`try_*` 返回该错误，`inc`/`set`/`add`/`observe` 把它计为一次观测失败（`observation_failures`）并跳过该次记录。未知、高基数 label 不自动合并进一个误导性的正常系列。`MetricsLimits` 默认限制 512 instruments、每 instrument 4096 系列、全实例 16384 系列、单 label 256 bytes、exposition 16 MiB。

计数器在内核中用 `u64`（不承诺累计溢出时的拒绝行为）；gauge 使用有限 `f64`，支持有序 add/set；histogram 接受有限非负值。Prometheus 的数值格式存在 IEEE-754 精度边界，超过 2^53 的整数可能近似表示。OTLP 整数样本是 i64；超过 `i64::MAX` 的 `u64` data point 不进入导出（不会被转换成 0 或负数），同一快照的其余 data point 照常导出，被跳过的点计入 `OtlpExportSnapshot::dropped_data_points`。没有承诺无限精度。

系列首次出现时（第一次 `bind`）分配 label 和绑定状态；预热后 `bind` 复用借用查询，绑定句柄的 counter/up-down/histogram 复用 OTel bound instruments，gauge 与 snapshot 由采集回调读取原子值。typed handle 记录路径不执行 exporter 网络调用，也不为预热系列复制标签字符串；上层 adapter 自身构造标签的成本仍需单独评估。系列在 provider 生命周期内保留，SDK 不提供 unregister；不能靠删除产品侧 handle 来回收 SDK 的系列预算。

**绑定 series（#454）**：记录只有一个入口：`ProductCounter::bind(labels)`（以及 `ProductGauge`、`ProductHistogram`、`ProductUpDownCounter`、`ProductSnapshotCounter`、`ProductSnapshotUpDownCounter` 的 `bind`）解析（或创建）一次系列，返回 `BoundCounter` / `BoundGauge` / `BoundHistogram` / `BoundUpDownCounter` / `BoundSnapshotCounter` / `BoundSnapshotUpDownCounter`；旧的带 labels 参数的一次性观测方法（`Product*::inc(labels, value)` 等）已删除。`bind` 时一次性校验标签（`InvalidLabels`、`SeriesLimit`、整数标签解析）并占用一次系列预算；禁用（noop）实例上不校验、不分配；provider 关闭后句柄的 `try_*` 返回 `Closed`，`inc`/`set`/`add`/`observe` 计数。标签固定时 `bind` 一次并在热路径复用句柄：之后 `inc`/`set`/`add`/`observe` 不再查表、不拿锁，只做原子状态更新（counter/histogram/up-down 记录到 OTel bound instrument，gauge/snapshot 由采集回调从原子读取），句柄可 clone 跨线程共享；标签每次变化时每次调用 `bind(labels)` 再记录，解析只拿一次系列表（成本与旧路径相同）。gauge 与 snapshot 都不写入同步 SDK gauge：值保存在本 crate 的 `AtomicU64`，采集回调从原子读取最新值（`set` 用 Release 发布，`add` 用 CAS 累加，首次更新前不导出），并发写入不会留下落后的 SDK 值；累计 snapshot 的只增规则在句柄上同样执行。`examples/recording_cost.rs` 测量单线程、每次 bind 的多线程争用与预绑定句柄的多线程成本。

## Provider、resource 与产品配置

`MetricsProvider::builder().build()` 创建无 reader 的 Noop provider。`enabled()` 为 false，仍可检查注册的 schema，但记录不会创建实际时间序列。编译 exporter feature 本身不改变这个默认行为。产品应把“编译支持”和“静态启用”分开：请求启用未编译能力时在启动阶段拒绝配置，关闭时跳过采样任务和昂贵标签计算。

```rust
use aster_forge_metrics::{MetricResult, MetricsProvider, MetricsResource};

fn create(instance_id: String) -> MetricResult<MetricsProvider> {
    MetricsProvider::builder()
        .with_resource(MetricsResource {
            service_name: "example-service".into(),
            service_version: env!("CARGO_PKG_VERSION").into(),
            environment: "production".into(),
            node_mode: "primary".into(),
            role: "api".into(),
            instance_id,
        })?
        .with_prometheus()?
        .build()
}
```

`with_resource` 要求非空 `service_name`；每个字段至多 128 bytes，不能包含控制字符。空的可选字段不导出。产品应生成每次进程启动唯一、进程内稳定的 instance ID，在创建 provider 前完成角色和环境判定。

| Rust 字段 | OTel resource attribute | Prometheus label |
| --- | --- | --- |
| `service_name` | `service.name` | `service_name` |
| `service_version` | `service.version` | `service_version` |
| `environment` | `deployment.environment.name` | `deployment_environment_name` |
| `node_mode` | `aster.node.mode` | `aster_node_mode` |
| `role` | `aster.role` | `aster_role` |
| `instance_id` | `service.instance.id` | `service_instance_id` |

产品身份、节点模式与进程职责是独立维度：例如 `service.name=asterdrive`、`aster.node.mode=primary/follower`、`aster.role=all/api/worker`。Forge 不定义产品枚举或拼接这些值；没有节点模式的产品可将 `node_mode` 留空。节点模式遵守相同的 128-byte/控制字符限制，`aster.node.mode` 与 `aster_node_mode` 均保留为资源身份，禁止业务 instrument 同名标签覆盖。

Prometheus 生成 target_info；产品显式调用 `with_profile(&PRODUCT_NAMESPACE, METRICS_PROFILE_VERSION)`（namespace 是 `ReverseDns`，例如 `com.astercosm.drive`）添加反向域名 service namespace 和统一 `astercosm-metrics/v1` schema。通用 builder 不替产品选择 namespace。Resource 属性附到样本。`job`、`instance` 由抓取配置附加，不混同于进程 instance ID。OTLP 使用显式 resource，不运行环境资源检测器。

provider 的 clone 共享实例，创建第二个 provider 才有独立系列和预算。共享 schema 和每套产品 schema 各注册一次，再 clone recorder/handles 注入消费者；重复注册名称会返回错误。

## 数值、schema 与资源预算

| 类型 | 记录 API | 值的边界与含义 |
| --- | --- | --- |
| Counter | `bind` → `BoundCounter::inc` / `try_inc` | `u64` 非负增量（累计溢出时行为未定义，不承诺拒绝） |
| Gauge | `bind` → `BoundGauge::set`、`add` / `try_set`、`try_add` | 有限 `f64`；可升可降，set/add 按系列同步 |
| Histogram | `bind` → `BoundHistogram::observe` / `try_observe` | 有限非负 `f64`；显式递增桶边界 |

macro 中 labels 是有序 schema，`bind` 的值按相同顺序和数量传入。 默认属性为字符串；descriptor 或 macro 链式调用 `.with_integer_labels(&["http.response.status_code"])` 将指定 key 声明为整数类型，记录时解析为 i64，非法值拒绝且不占系列预算；整数标签按解析后的值归并 series（`"200"` 与 `"0200"` 指向同一 series），空值仍省略并按缺失处理（不同于 0）。整数 key 必须是 labels 的唯一子集。OTLP 保留整数，Prometheus 将属性呈现为标签文本。subsystem 非空时 OTel 名为 `subsystem.name`；属性允许点分 key。Prometheus 自动转换下划线、单位和 Counter 后缀，公开 `descriptor.prometheus_name()` 供消费端验证。转换后属性、指标和 histogram 派生名冲突在整批注册时拒绝。

| `MetricsLimits` 字段 | 默认值 | 构建时上限 |
| --- | --- | --- |
| `max_instruments` | 512 | 4096 |
| `max_series_per_instrument` | 4096 | 65536 |
| `max_total_series` | 16384 | 1048576 |
| `max_label_bytes` | 256 bytes | 4096 bytes |
| `max_exposition_bytes` | 16 MiB | 64 MiB |

预算均须大于零；通过 `builder.with_limits(...)` 显式调整。每个 descriptor 最多八个 label。预算控制内存和输出规模，不能代替产品有限枚举分类。路由使用模板；用户 ID、文件名、对象 key、完整 URL、SQL、token 和其他凭据不能进入 labels。未知分类应在产品边界映射到有限的 `unknown`/`other`，不要把原始输入直接交给 recorder。

内核超限拒绝新系列，已有系列可继续记录；不会悄悄把不同业务对象汇入正常标签。系列不能 unregister，删除 handle 不释放 SDK 已注册的系列。长时间运行服务必须按最大可能组合数设计标签，而不是按一次请求的标签数估算。标签值可以是任意 UTF-8（受字节上限约束）；Prometheus 文本格式里换行、引号和反斜杠由 `prometheus` crate 的 `TextEncoder` 转义（`\n`、`\"`、`\\`），仓内导出测试用含换行的标签值钉住这一行为；OTLP 是二进制格式，没有注入面。

## 通用指标与兼容

`InfrastructureMetricsRecorder` 采用 [Aster Metrics v1](/guide/metrics-profile/)。标准 HTTP/DB/process instrument 使用 OTel 语义，扩展采用 `aster.*`，旧序列直接删除；升级须同步 dashboard/规则，不能双发相加。

`process.cpu.time` 是秒累计 ObservableCounter，`process.memory.usage` 是 ObservableUpDownCounter/By；采样写绝对值，重复 scrape 和双 reader 不重复累加。首次采样成功前省略未知值，allocator 转为 bytes。updater 采样，scrape 只读内存。

HTTP `route` 必须是路由模板；DB 只记录 backend/kind/status/elapsed，不记录 SQL。资源身份通过 `MetricsResource` 显式注入，不读取 SDK 环境资源检测器；产品应在每次进程启动时生成、并在进程内保持稳定的 `service.instance.id`，避免多个 OTLP 实例覆盖同一累计系列。产品用户、文件、对象 key、URL、SQL 和凭据不能成为指标 labels。

## OTLP

`OtlpMetricsConfig` 显式持有完整 `/v1/metrics` endpoint、headers、timeout、interval、请求/响应大小上限。只实现 HTTP/protobuf；不提供无效的 gRPC、traces 或 logs 开关。不读取 `OTEL_*` 或 SDK credential headers；禁止重定向、URL 用户信息、query/fragment、保留 transport headers 和畸形 header。

`outbound_http: Option<aster_forge_http::HttpClientBuilder>` 是产品的出站 HTTP 配置（proxy、信任根、User-Agent），
和产品给 external_auth 的 client 一样只配置一次。exporter 只覆盖两项：`timeout` 和 `connect_timeout` 都设为 `OtlpMetricsConfig::timeout`；
proxy、信任根、User-Agent 和连接池设置原样保留。exporter 用的是 blocking client，没有 idle-read 计时器和 async observer，
所以 builder 上的 `read_timeout` 和 `observer` 对它不生效。Forge 在专用线程上 `build_blocking()`，产品不会碰到「在 async runtime 内构造 blocking client」的 panic。

`None` 使用 Forge 的默认：直连（不读代理环境变量）、HTTPS 使用系统信任。TLS 后端始终是产品在 `aster_forge_http` 上编译期选定的那个（RFC 0003）。
从配置构造 provider 只有一个入口：`ObservabilityConfig::create_provider(&identity, otlp_outbound_http)`。第二个参数是 `Option<OtlpOutboundHttp>`：开 `otlp` 时 `OtlpOutboundHttp` 就是 `aster_forge_http::HttpClientBuilder`，产品把给 external_auth 的同一个 builder 传进来；不开 `otlp` 时这个类型没有值，参数只能是 `None`，所以同一行调用在两种构建下都能编译。要记录共享的基础设施指标，把 provider 交给 `InfrastructureMetricsRecorder::new`（或像 Drive 那样和产品自己的 instrument 组合）。

同一 OTel MeterProvider 为 Prometheus 与 OTLP 分别维护 reader aggregation。OTLP 使用 cumulative temporality 与 descriptor buckets；重启会有新的 start timestamp。失败在下一周期重发累计快照，没有业务重试队列；scrape 不触发 push。只有 collector 成功确认才更新本地成功时间，不代表下游平台已经持久化。

`provider.otlp_diagnostics()` 提供本地成功/失败累计值、最后成功时间、已跳过 data point 数、最近一次请求编码大小和连续失败次数（`OtlpExportSnapshot` 的 `successes`、`failures`、`last_success_unix_seconds`、`dropped_data_points`、`last_request_bytes`、`consecutive_failures` 字段），不依赖故障 exporter 自报。`last_request_bytes` 是最近一次构造出的请求编码字节数（未发送也记录，0 表示还没尝试过）；它大于 `max_request_bytes` 说明整份快照被拒绝发送。`consecutive_failures` 是自上次成功以来的连续失败次数，成功后归零；collector 永久拒绝同一份快照时它会持续增长。infrastructure updater 把同一份快照同步到 Prometheus 序列 `aster_telemetry_exports_total{exporter="otlp"}`、`aster_telemetry_export_failures_total{exporter="otlp"}`、`aster_telemetry_export_dropped_data_points_total{exporter="otlp"}`、`aster_telemetry_export_last_success_seconds{exporter="otlp"}`。endpoint、headers 和远端错误响应不出现在 Debug、错误或这些 labels 中。

导出失败按边沿记录：一次故障的第一次失败记 `WARN`（带 `error`），之后每个周期的重复失败记 `DEBUG`，恢复后的第一次成功记一条 `INFO`（`OTLP metrics export recovered`）。编码后超过 `max_request_bytes` 的整份快照不发送并计为失败，第一次失败带 `request_bytes` 与 `max_request_bytes` 说明超限，之后的重复仍是 `DEBUG`，大小同时保留在 `last_request_bytes`。`partial_success` 有拒绝数据点或错误消息、非 200 响应等也都按整次失败重试（没有隐藏重试队列，下个累计快照自然重发）；若同一次故障连续失败 10 次仍不恢复（例如 collector 永久拒绝部分数据点，或快照永久超限），第 10 次额外记一条升级 `WARN`（带 `consecutive_failures` 和 `error`），之后仍是 `DEBUG`，`consecutive_failures` 持续增长供 health 读取。边沿没有迟滞，`interval` 的 1s 下界保证振荡最多每秒一对 `WARN`/`INFO`。跳过超出 OTLP int64 范围的 `u64` data point 单独走一条边沿：第一次记 `WARN`（带 `dropped_data_points`），重复记 `DEBUG`，不再跳过时记 `INFO`（`OTLP metrics export no longer skips out-of-range data points`）。系统指标采样器的初始化失败与采样任务失败同理。

### OTLP 完整配置示例

`OtlpMetricsConfig` 没有隐式部署默认值；产品明确填写各个字段。以下同时启用 pull 与 push，需要两个 exporter feature：

```rust
use aster_forge_metrics::{MetricResult, MetricsProvider, OtlpMetricsConfig};
use std::{collections::BTreeMap, time::Duration};

fn create() -> MetricResult<MetricsProvider> {
    let builder = MetricsProvider::builder().with_prometheus()?;
    let (builder, diagnostics) = builder.with_otlp(OtlpMetricsConfig {
        endpoint: "http://127.0.0.1:4318/v1/metrics".into(),
        headers: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        interval: Duration::from_secs(30),
        max_request_bytes: 16 * 1024 * 1024,
        max_response_bytes: 64 * 1024,
        // Or Some(HttpClient::builder().proxy(..)): the product's transport.
        outbound_http: None,
    })?;
    let provider = builder.build()?;
    let _initial_snapshot = diagnostics.snapshot();
    Ok(provider)
}
```

上例为便于展示省略 resource；生产环境应像前例一样注入唯一实例身份。endpoint 是完整 signal URL，库不会自动追加 `/v1/metrics`；部署时必须填 collector 实际接收 metrics 的路径。

| 配置 | 约束 |
| --- | --- |
| endpoint | HTTP/HTTPS、必须有 host，不能有 URL 用户信息、query 或 fragment |
| timeout | 大于零、不超过 60s，且不超过 interval |
| interval | 1s 到 1h；下界同时保证无边沿迟滞的失败日志在振荡时最多每秒一对 WARN/INFO |
| headers | 最多 16 个；每个值最多 4096 bytes，名称和值必须为合法 HTTP header |
| 保留 headers | 不接受 `content-type`、`content-length`、`host`、`connection`、`transfer-encoding` |
| 请求预算 | 大于零，最多 64 MiB；整份快照编码后超过它就不发送，按失败重试并记录 `last_request_bytes` |
| 响应预算 | 大于零，最多 1 MiB |

不接受重定向。代理取决于 `outbound_http`：为 `None` 时直连，不读代理环境变量；需要代理时传入配置了 proxy 的产品 builder（`HttpClient::builder().proxy(..)`，或保留其默认的系统代理），exporter 原样保留它的 proxy 设置。SDK 定期 worker 负责后台发送，业务记录不执行网络 I/O。HTTP 成功还必须得到可接受的 OTLP acknowledgement；部分拒绝等情况按失败处理。Debug、错误、诊断计数不暴露 endpoint、headers 或远端响应体。

### 通用基础设施 schema

所有名称为实际导出名；C = counter，G = gauge，H = histogram。health、allocator、exporter、`aster.cache.*` 和 `db.client.*` 项分别需要对应 feature（`runtime-health`、`allocator-metrics`、`otlp`、`cache`、`db`）。

精确 OTel 名、Prometheus 名、单位和类型见受测合同 fixtures/profile-v1.txt（crate tests 目录）。主要变化：

| OTel instrument | Prometheus family | 类型/单位 |
| --- | --- | --- |
| http.server.request.duration | http_server_request_duration_seconds | Histogram/s |
| http.server.active_requests | http_server_active_requests | UpDownCounter/{request} |
| db.client.operation.duration | db_client_operation_duration_seconds | Histogram/s |
| aster.cache.redis.circuit.transitions | aster_cache_redis_circuit_transitions_total | Counter/{transition}，`state`=opened/closed，`reason`=unavailable/timeout（仅 opened） |
| aster.cache.redis.command.failures | aster_cache_redis_command_failures_total | Counter/{failure}，`operation` |
| aster.cache.startup.fallbacks | aster_cache_startup_fallbacks_total | Counter/{fallback} |
| aster.cache.group.delete.collapses | aster_cache_group_delete_collapses_total | Counter/{collapse} |
| aster.cache.gcra.events | aster_cache_gcra_events_total | Counter/{event}，`event`=redis_unavailable/redis_unfit/checks_deferred/late_checks_failed/fallback_used/capacity_exhausted（每个事件一个名字，没有兜底标签，#614），`source`=backend/local_fallback（仅 capacity_exhausted） |
| db.client.connection.count/max | db_client_connection_count/max | ObservableUpDownCounter/{connection} |
| process.cpu.time | process_cpu_time_seconds_total | ObservableCounter/s |
| process.memory.usage | process_memory_usage_bytes | ObservableUpDownCounter/By |
| process.uptime | process_uptime_seconds | Gauge/s |
| aster.runtime.ready | aster_runtime_ready | Gauge/{state} |
| aster.runtime.health.status | aster_runtime_health_status | Gauge/{state} |
| aster.task.handler.active/duration | aster_task_handler_active/duration_seconds | UpDownCounter/Histogram |
| aster.observability.failures | aster_observability_failures_total | ObservableCounter/{failure} |
| aster.telemetry.export.dropped_data_points | aster_telemetry_export_dropped_data_points_total | ObservableCounter/{data_point}，`exporter` |

标准属性为 http.request.method/url.scheme/http.route/http.response.status_code/error.type、db.system.name/db.operation.name、db.client.connection.pool.name/state。未知的可选属性省略；HTTP outcome 是有限 transport 分类，不是事务提交确认。auth/config/task/external 等扩展位于 aster 命名空间；旧序列删除。

ready 是实际端点结果 0/1；diagnostic health 独立保持 healthy=0/degraded=1/unhealthy=2。task retry 的已确认转换同时增加 retry counter。heap 以 bytes 记录，kind 为 allocated/peak/resident，只记 `aster_forge_alloc::AllocStats` 中当前构建有的那几项（系统 allocator：allocated、peak；`jemalloc-stats`：allocated、resident）。OTLP exporter 累计成功/失败改为 ObservableCounter，不反复累加快照；因超出 OTLP int64 范围被跳过的 data point 同样由快照同步为 `aster.telemetry.export.dropped_data_points`。

库提供 schema 与记录入口，不会自动拦截全部 HTTP/SQL/auth 流程。产品须显式接入 middleware、数据库 adapter、任务状态转换和认证流程。auth recorder 只接收有限的 action/status/reason，不拥有产品登录策略或用户身份。histogram 精确桶定义可通过 `provider.descriptors()` 或 `src/infrastructure.rs` 查询；变更桶、名称、labels 和单位均应视作监控 schema 变更。

## Runtime 与关闭

产品持有显式 provider/recorder，向 DB、HTTP middleware 和任务注入 recorder；通过 `aster_forge_observability` 注入 exposition resource。系统 updater 每个实例只启动一次，取消时结束，不在 scrape 中执行。

停止 HTTP/worker producer，等待仍产生指标的 audit、mail 和业务任务退出后，再 `provider.shutdown(timeout).await`。`force_flush` 和 shutdown 共用有界生命周期额度。超时仅表示调用者停止等待；blocking job 仍持有额度，可通过 `shutdown_result()` 读取真正结果，不允许超时后无限堆后台任务。成功/失败结果均缓存，关闭后的 handles 拒绝记录。产品决定 exporter 故障是否影响启动、readiness 或退出码。

### 系统 updater 的显式启动

```rust
use aster_forge_metrics::{InfrastructureMetricsRecorder, MetricsRecorder};
use tokio_util::sync::CancellationToken;

async fn run_sampler(recorder: InfrastructureMetricsRecorder) {
    let stop = CancellationToken::new();
    if let Some(task) = recorder.system_metrics_updater_task(stop.clone()) {
        let worker = tokio::spawn(task);
        // 实际服务在 shutdown hook 中取消，并等待 worker 退出。
        stop.cancel();
        let _result = worker.await;
    }
}
```

每个实例只启动一次 updater。它立即开始首轮采样，之后每 15s 采样；错过 tick 时跳过补偿，不堆积采样任务。系统刷新在 blocking pool 中进行，Noop 不返回 updater。OTLP diagnostics 在采样时同步到通用指标，因此通过 metrics 看到的诊断可能落后一个采样周期；直接 `snapshot()` 可读取本地最新计数。

系统采样使用 `sysinfo 0.40`，最低 Rust 版本仍为 1.95。`System` 在 blocking pool 内按需初始化；初始化失败时记录警告并在下个采样周期重试，uptime、allocator 和 OTLP diagnostics 采样继续进行。初始化成功后复用同一个 `System`，保留进程 CPU 采样状态。

### 错误分类与排查

| `MetricError` | 常见原因与处理边界 |
| --- | --- |
| `InvalidConfiguration { field, problem }` / `Config` / `Initialization` | 启动配置或 exporter 初始化失败。`InvalidConfiguration` 给出字段路径和 `MetricConfigProblem`（不含值）；`Config` 是配置自身校验（`ValidatableConfig`）失败，`ConfigCoreError` 在 `source()` 里。产品映射为启动错误。`MetricError` 不再实现 `PartialEq`，按变体 match（#307） |
| `InvalidDescriptor` / `DuplicateRegistration` / `WrongKind` | schema 或 typed handle 使用错误；启动/测试时修正 |
| `InstrumentLimit` / `SeriesLimit` / `InvalidLabels` | 预算或标签设计错误；检查有限分类及系列组合 |
| `InvalidValue` | 非有限/负 histogram、无效 gauge |
| `Unavailable` | 当前实例没有所需 exporter，例如 OTLP-only 被用于 pull |
| `Busy` / `Timeout` | gather 或生命周期额度占满、等待超时；避免无限重试 |
| `Export` | 编码、大小或 reader 导出失败；检查预算及本地诊断 |
| `Closed` / `Shutdown` | 关闭后记录或 SDK 关闭失败；检查 producer 退出顺序 |

convenience API 跳过失败观测并累计 provider 本地失败数，采样为 `aster.observability.failures{component=metrics,operation=record}`，不让指标错误改变业务事务。控制边界用 `try_*`。exporter 故障是否降低 readiness 由产品决定。

## API 迁移

| 旧接口 | 替换 |
| --- | --- |
| 全局 `init_configured_or_noop` / `prometheus::init_metrics` | `MetricsProvider::builder()` + 显式 reader + `build()` |
| `PrometheusMetricsRecorder` | `InfrastructureMetricsRecorder::new(provider)` |
| `ProductMetrics::register()` | `ProductMetrics::register(&provider)` |
| `prometheus::Product*` handles/errors | crate 根的 `ProductCounter/Gauge/Histogram`、`MetricError` |
| 全局 `export_metrics` | 注入 provider 的 exposition resource |
| 全局 health report | 注入的 recorder `record_health` |
| `aster_forge_metrics::{DbMetricsRecorder, DbQueryMetric, DbMetricBackend, DbQueryKind, SharedDbMetricsRecorder}` | `aster_forge_db` 里的同名类型；`NoopDbMetrics`、`as_label()`、`status_label()` 删除，label 映射只在 `DbClientMetrics` 里 |
| `MetricsRecorder: DbMetricsRecorder`（`enabled()` 来自 supertrait） | `MetricsRecorder::enabled()` 是 trait 自己的必需方法；不再有 supertrait |
| `connect_with_metrics(&cfg, shared_recorder)` 等四个连接函数 | `cfg.opener().metrics(Arc::new(DbClientMetrics::new(&provider)?)).open()`，migration 后 `attach_reader()` |
| `MetricsRecorder::db_pool(pool, idle, used, max)` | `DbClientMetrics` 的 `record_db_pool(&DbPoolMetric)`；`DbHandles::record_pool_metrics(identity)` 用句柄保存的 recorder |
| `InfrastructureMetricsRecorder` 记录 DB 查询 | 不再记录；同一个 provider 上另建 `DbClientMetrics` |

旧全局实现直接删除，不保留平行 registry 或双写。AsterDrive 已合并实例级消费迁移；其他外部产品需要按本表升级，不能将 Forge 库内通过当作已经接入所有消费者。

多线程记录成本（`recording_cost` 的 threaded 部分）用于判断系列表锁的争用：每次调用 `bind` 的路径每次观测拿每 instrument 的 `Mutex<HashMap<标签, Series>>`，2–8 线程下每观测成本随线程数上升、吞吐不随核数线性增长；预绑定句柄走原子，各线程绑定自己 series 时 1→8 线程每观测成本不上升，共享同一 series 时受硬件原子争用限制（与直接用 OTel SDK bound instrument 的测量一致），仍不经过任何锁。

## 验证入口

```bash
cargo test -p aster_forge_metrics --no-default-features
cargo test -p aster_forge_metrics --features backend-prometheus
cargo test -p aster_forge_metrics --features otlp
cargo test -p aster_forge_metrics --all-features
cargo run --release -p aster_forge_metrics --features backend-prometheus --example recording_cost
```

测试覆盖实例隔离、整批注册、schema、数值/基数、并发记录、Noop、关闭、真实本地 OTLP receiver 和双导出；微基准只测预热后记录成本（单线程、每次 bind 的多线程争用、预绑定句柄多线程），不代表产品端到端吞吐损失。

参考消费者为 AsterDrive `crates/aster_drive_metrics` 和 bundled Actix template；产品 upload、quota、blob cleanup 和 remote 语义不进入 Forge。


## v1 API 与能力边界

HTTP recorder 增加显式 scheme 参数，全部内部调用方同步迁移，不保留转发 facade。Actix/Axum 在 body EOF/error/drop 完成计量，探针与 scrape 固定路径排除。未知 route/status 作为空属性并在导出时省略。with_profile(namespace, version) 显式选择产品 Resource schema。

role_readiness(RoleReadiness::{Ready, NotReady}) 来自产品 ready 端点同一结果；record_http_stream_failure 用 `StreamFailure::{Cancelled, Transport}` 区分客户端取消和传输错误；health diagnostics 0/1/2 独立。句柄以 `DbClientMetrics` 打开时，DbHandles::record_pool_metrics("main") 把原生 idle/used/max 交给它的 `record_db_pool`，应用唯一池身份与 writer/reader 角色组合名称，不执行 SQL。task_handler_active/finished 是本地 handler 执行事实，不保证持久业务成功。其他已确认任务状态转换另计。累计 CPU 合并模式来源于 sysinfo，不伪造 user/system 拆分。库不声明尚未实现的 outbound HTTP/RPC、完整 lease/recovery 遥测。

## OTLP 的 TLS 编译选择

metrics 是中间 crate，不选 TLS（RFC 0003）：没有 TLS feature，依赖 `aster_forge_http` 时 `default-features = false`。OTLP exporter 用产品在 `aster_forge_http` 上选的后端（例如产品依赖 `aster_forge_http` 的默认 `rustls-aws-lc-rs`，或 `default-features = false, features = ["native-tls"]`）。仅 HTTP 的本地 Collector 可不选择 TLS；`https` 端点在没有 TLS 后端的构建里于 `validate()`（启动时）以 `MetricError::Tls` 失败，`source()` 是写明应开哪个 feature 的 `aster_forge_tls::TlsNotCompiled`（经由 `aster_forge_http::require_tls`）。JSON/form/multipart 不随 protobuf exporter 隐式启用。
