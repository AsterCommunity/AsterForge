---
title: "aster_forge_logging"
---

> API 参考：[docs.rs/aster_forge_logging](https://docs.rs/aster_forge_logging)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_logging` 是 Forge 唯一的日志 API（#295），也负责产品启动时安装日志：

- 事件和 span 宏、`Span`、`Instrument`、脱敏类型 `Sensitive<T>`、共享字段名；
- `[logging]` 配置段 `LoggingConfig` 及其校验；
- 产品按 cargo feature 选一次的输出，以及把只用 `log` 的第三方库接到同一条事件总线上的桥。

它是 L0 crate（RFC 0001），不依赖任何 Forge crate。`tracing` 只是它内部的事件总线：它不 re-export `tracing` 或 `log`，宏通过隐藏的 `__private` 路径展开。以后要换掉 `tracing`，只改这一个 crate。

不负责的内容：产品审计日志、request id 等业务上下文、指标上报（`aster_forge_metrics`）、HTTP 观测端点（`aster_forge_observability`）。

## 记日志

```rust
use aster_forge_logging::{debug, warn};

debug!(backend = "sqlite", max_connections, "SQLite PRAGMAs applied");
warn!(mail_outbox_id, %error, "mail delivery failed; scheduled retry");
```

五个级别宏 `error!`、`warn!`、`info!`、`debug!`、`trace!` 的语法刻意收窄：

| 写法 | 记录 |
| --- | --- |
| `name = value` | 基本类型（整数、浮点、`bool`、`&str`） |
| `name = %value` | `Display` |
| `name = ?value` | `Debug` |
| `name`、`%name`、`?name` | `name = name` 的简写 |

- 字段在前，最后是**必填**的字符串字面量消息，消息里不能有 `{` 或 `}`：值一律放字段。
- 字段名是一个标识符，没有点号名、没有字符串名。
- 没有 `target:`、`parent:`、`name:` 覆盖；target 永远是调用处的模块路径，产品按它过滤。

span 框住一个工作单元：

```rust
use aster_forge_logging::{Instrument, record, span};

let span = span!(DEBUG, "db_transaction", attempt, outcome = _);
let result = async { /* … */ }.instrument(span.clone()).await;
record!(span, outcome = "committed");
```

- `span!(LEVEL, "name", 字段…)`，`LEVEL` 是 `ERROR`、`WARN`、`INFO`、`DEBUG`、`TRACE`；`name = _` 声明之后用 `record!` 补的字段。
- 异步代码用 `Instrument::instrument` / `in_current_span`；同步代码用 `span.enter()`，guard 不能跨 `.await`。
- `with_current_dispatch()` 让 spawn 出去的 future 保持创建处的 dispatch，测试的捕获因此能跟到子任务里。
- 不提供 `#[instrument]`：它默认用 `Debug` 记录所有参数，正是要堵住的泄漏路径。真有需要再加 proc macro，强制 `skip_all`。
- `enabled!(LEVEL)` 用来保护只为日志才做的工作，比如为一个耗时字段读时钟。

### 零开销

宏展开成直接调用 `tracing::event!` / `span!`，外加对字段名和消息的 `const _` 断言。断言在 `cargo check` 时求值，运行时没有代码。级别关闭时不求值任何字段表达式、不分配，`record!` 对关闭的 span 也不求值。`span!` 在建 span 之前先检查级别：开了 `tracing/log`（actix 会开）而还没装任何 dispatcher 时，`tracing` 会为了往 `log` 输出而求值关闭的 span 的字段，`tests/span_before_dispatcher.rs` 在单独的测试进程里守住这一点。`macros/tests.rs` 在只开 WARN 的 subscriber 下调用 1000 次，计数为 0。release 汇编和直接写 `tracing::info!` 逐条相同。

### 编译期检查

- 字段名在 `fields::DENIED` 里（`password`、`token`、`code`、`email`、`to`、`from`、`subject`、`path`、`url`、`value` 等，精确匹配）就编译失败，事件、span、`record!` 和简写形式都一样。`template_code`、`error_kind` 这类精确的名字可以用。原始标识符按去掉 `r#` 后的名字比较，所以 `r#token` 和 `token` 一样被拒。`message` 也被拒：它是事件正文，由字符串字面量给出，同名字段会和正文撞在一起。没有逃生口：改成说清楚值是什么的名字（`temp_dir`、`route`、`endpoint_host`）。
- 消息带 `{`/`}`、缺消息、用了不支持的语法，都编译失败。
- `Sensitive<T>`：`Debug` 打印 `<redacted>`，没有 `Display`、没有 `Serialize`、没有 `Hash`（否则调用方的 `Hasher` 会拿到原值）、不是字段值，所以 `%secret` 和 `secret = s` 都编译不过，`?secret` 只打印 `<redacted>`。用 `expose()` / `into_inner()` 取值，review 能看到每一处。

`fields` 模块的文档列出共享字段名（`backend`、`table`、`task_id`、`attempt`、`outcome`、`error_kind`、`*_ms` 等）和级别规则：Forge 返回给调用方的失败不再记 WARN/ERROR；INFO 只给运维默认想看的、每个进程或每次故障 O(1) 次的状态变化；新事件默认 DEBUG。

## Cargo 接入

产品选输出（默认 `fmt`）：

```toml
[dependencies]
aster_forge_logging = { git = "https://github.com/AsterCommunity/AsterForge" }
```

Forge crate 和库只用 API，不选输出：

```toml
[dependencies]
aster_forge_logging = { git = "https://github.com/AsterCommunity/AsterForge", default-features = false }
```

| Feature | 内容 |
| --- | --- |
| `fmt`（默认） | tracing-subscriber 的 fmt 输出：text 或 JSON，写 stdout 或（滚动）文件，后台非阻塞写入 |
| `log` | 把每个事件连同 span 上下文转发给一个 `log::Log`（`fast_log` 等），见[转发到 log](#转发到-log) |
| `test-support` | `test_support::CapturedLogs`，只用于 dev-dependencies |

以后的 OTLP、journald 也是各自一个 feature、一个 `OutputConfig` 变体。

## 配置

```toml
[logging]
level = "info"                     # off | error | warn | info | debug | trace
targets = { aster_forge_db = "debug", "sqlx::query" = "warn" }

[[logging.outputs]]
kind = "console"
format = "text"                    # text | json

[[logging.outputs]]
kind = "file"
path = "logs/aster.log"
format = "json"
rotation = "daily"                 # never | hourly | daily（默认 daily）
retention = 7                      # 保留的滚动文件数，或 "all"；默认 5，只能配合滚动
```

- 整段省略等于 `level = "info"` 加一个 text 控制台输出。
- `level`、`format`、`rotation` 是枚举，写错的值在解析时就被拒绝；未知键也被拒绝，所以旧形状（顶层的 `format`、`file`、`enable_rotation`、`max_backups`）加载失败而不是被悄悄忽略。
- `LoggingConfig::validate()` 检查其余规则：至少一个输出；输出的 feature 已编译（错误里写明要开哪个 feature）；控制台和 `log` 输出各最多一个；文件路径不重复（先按字面规范化：去掉 `.`、按字面消掉 `..`，不访问文件系统，所以 `a.log` 和 `./a.log` 是同一个文件）、以 UTF-8 文件名结尾且文件名不以 `.` 结尾；`retention` 只能配合滚动；带清理的滚动输出不能和另一个文件输出同目录且清理模式能匹配到对方的文件（`RetentionDeletesOtherOutput`，错误里写明两个输出）；校验不读工作目录，绝对路径和相对路径、或开头 `..` 层数不同的相对路径无法判断是否同目录，按可能同目录处理；`targets` 的键是模块路径。
- 产品根配置直接嵌入 `LoggingConfig`，打开 `aster_forge_config` 的 `logging` feature，`load_config` 就在加载时跑这些规则（见 [aster_forge_config](/crates/aster_forge_config/#配置段校验契约)）。
- 滚动文件名把日期放在主名和扩展名之间：`logs/aster.log` → `logs/aster.2026-12-06.log`（按小时滚动是 `aster.2026-12-06-13.log`，UTC）。清理只删除同一目录下名字恰好是 `<主名>.<日期>.<扩展名>`、且日期按滚动格式能解析的普通文件，保留当前打开的文件（按记录下来的确切文件名排除，无论日期，时钟回拨到更新的文件之后也不会删它），其余按日期取最新的补满 `retention` 个；`aster.backup.log`、`aster.log.bak`、日期非法的文件、子目录和其他目录都不会动。启动时清理一次，之后每次轮转成功后再清理。
- 轮转由 Forge 自己做（`output/fmt/rotating.rs`）：每个周期的文件由它自己打开并记下确切路径，文件名和 tracing-appender 0.2.5 的滚动 appender 逐字节相同，所以它以前写的文件照样被识别和清理。到了滚动边界，第一次写入去打开下一个周期的文件；打不开（权限、只读等）就继续写当前文件，每个周期在 stderr 报一次，之后每次写入都重试（写入在 non-blocking 的后台线程上，失败的 `open` 不拖慢请求线程，问题修好后下一条日志就恢复轮转），这期间不清理。时钟回拨时继续写当前文件，直到时钟再次越过边界。tracing-appender 自带的滚动和清理都不用：它自己读时钟选文件，打不开新文件时悄悄继续写旧文件；它的清理按前缀和后缀匹配，会误删邻居文件。

### 过滤和 `RUST_LOG`

过滤只有 `target=level` 一种语义：默认级别加按模块路径前缀匹配的目标级别，最长匹配优先；不支持 span、字段指令和正则（Q-L3）。

- `RUST_LOG` 有效时**整体替换** `level` 和 `targets`，语法是逗号分隔的 `level` 或 `target=level`，级别不分大小写。没写裸级别时，只记录列出的目标。启动后以 INFO 记一次 "RUST_LOG replaces logging.level and logging.targets"，带 `rust_log` 字段。
- `RUST_LOG` 无效（未知级别、不是模块路径的 target、`a[span]=debug` 这类指令、非 Unicode）时拒绝启动，错误写出出错的那一条（Q-L2）。空白值等同未设置。

## 初始化

```rust
let _logging = aster_forge_logging::Logging::from_config(&config.logging).init()?;
// 持有 `_logging` 直到进程退出：drop 时冲刷并停止写入线程，冲刷 `log` 目标
```

`init` 校验配置段、解析过滤、打开每个输出，然后先装 `tracing-log` 桥（只用 `log` 的库，比如 reqwest、rustls，通过它进入同一条总线；`LogTarget::Installed` 时不装，见下文），再装全局 subscriber。以下情况都返回 `LoggingInitError`，服务不应继续启动（Q-L1）：

| 变体 | 情况 |
| --- | --- |
| `Config` | 配置段不合规 |
| `RustLog` | `RUST_LOG` 无效 |
| `File` | 文件或目录无法创建、打开 |
| `SubscriberInstalled` | 已有全局 tracing subscriber |
| `LogLoggerInstalled` | 已有全局 `log` logger，桥装不上 |
| `LogTargetMissing` / `LogTargetUnused` / `LogLoggerMissing` | `log` 输出与 `LogTarget` 不匹配（feature `log`） |

原来的 `init_logging` 和 `LoggingInitResult::warning` 已删除：文件打不开不再回落 stdout，重复安装和无效 `RUST_LOG` 不再只是告警。

### 转发到 log

配置里写 `kind = "log"`，代码里用 `Logging::log_target` 给出目标：

- `LogTarget::Logger(Box<dyn log::Log>)`：产品把 logger 交给 Forge，**不要**自己装成全局 logger。Forge 把桥装成全局 `log` logger，再直接调用这个 logger，所以只用 `log` 的库的事件也带 span 上下文。这个 logger 自己不能再通过 `log` 宏记日志，否则会绕回来。
- `LogTarget::Installed`：产品已经全局安装了自己的 logger。Forge 转发到 `log::logger()`，不装桥；只用 `log` 的库直接到达产品的 logger，不经过 Forge 的目标过滤，也没有 span 上下文。没有装 logger 时初始化失败。

每条 `log::Record` 带事件的 target、模块、文件和行号；消息前缀是 span 路径（`migrations:migrator: Applying all pending migrations`），给只打印消息的 logger 看；key-value 里依次是每个 span 的字段 `span.field` 和事件自己的字段（Q-L5）。被级别过滤掉的事件到不了这个输出。

**`fast_log`（1.7.10）只能用 `Installed`**：`fast_log::init` 把 logger 放在进程级静态变量里并直接调用 `log::set_logger`，`Logger::log` 读的也是这个全局实例，没有不安装就交出 logger 的 API。所以先 `fast_log::init(..)`，再 `log_target(LogTarget::Installed)`。另外 `fast_log` 只格式化消息、不输出 key-value，span 路径前缀因此是它能看到的唯一上下文。

## 测试

开 `test-support`（只放 dev-dependencies）：

```rust
use aster_forge_logging::test_support::CapturedLogs;

let logs = CapturedLogs::new();
logs.capture(|| aster_forge_logging::debug!(attempt = 2_u32, "retry scheduled"));
assert_eq!(logs.events()[0].field("attempt"), Some("2"));
assert!(!logs.text().contains("secret-value"));
```

- 捕获只作用于 `capture` 的闭包或 `capture_future` 的 future，不装全局 subscriber，测试可以并行。
- 捕获所有级别，所以能证明某个值在 TRACE 也不出现。
- `events()` 给结构化的级别、target、消息、字段和外层 span；`text()` 每个事件一行。
- 测试不需要依赖 `tracing` 或 `tracing-subscriber`。

## 参考项目

- AsterDrive：容器部署和运维文档里的日志配置，接入时要换成新的配置段形状。
- AsterYggdrasil：轻量服务启动链路里如何保存 logging guard。

本地日志接入不等于 traces：OTLP logs 输出和 trace_id/span_id 关联由 [#45](https://github.com/AsterCommunity/AsterForge/issues/45) 跟踪。
