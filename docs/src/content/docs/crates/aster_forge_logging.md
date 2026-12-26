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
warn!(mail_outbox_id, error = &error as &dyn std::error::Error, "mail delivery failed; scheduled retry");
```

五个级别宏 `error!`、`warn!`、`info!`、`debug!`、`trace!` 的语法刻意收窄：

| 写法 | 记录 |
| --- | --- |
| `name = value` | 基本类型（整数、浮点、`bool`、`&str`） |
| `name = %value` | `Display` |
| `name = ?value` | `Debug` |
| `name`、`%name`、`?name` | `name = name` 的简写 |
| `error = &e as &dyn std::error::Error` | 错误和它的 source 链 |
| `error = ?EscapedChain::new(&e)` | Forge 不掌控文本的错误，整条链逐段转义 |

- 字段在前，最后是**必填**的字符串字面量消息，消息里不能有 `{` 或 `}`：值一律放字段。
- 字段名是一个标识符，没有点号名、没有字符串名。
- 没有 `target:`、`parent:`、`name:` 覆盖；target 永远是调用处的模块路径，产品按它过滤。
- 错误一律写成 `error = &e as &dyn std::error::Error`，不写 `%e`、`?e` 或 `e.to_string()`（#307 R6）：`%e` 只打印最外层的 `Display`，按 R2 包装的原因就丢了。text 输出把 source 链写成 `error=<Display> error.sources=[<原因>, …]`；JSON 输出在 `fields` 里写 `"error": "<Display>"`，有原因时再写 `"error.sources": ["<原因>", …]`（由近到远）；`log` 输出和测试捕获的值与 text 输出相同。Forge 不掌控文本的错误（产品回调和产品 trait 的 `E`、第三方或服务商的错误文本）写成 `error = ?EscapedChain::new(&e)`：source 链的每一段都写成转义后的字符串字面量，用 `": "` 连接，换行和 ANSI 转义序列伪造不出日志行。转义只防伪造，不审查内容：文本可能回显请求、回复或个人数据时，改记分类（`error_kind`），或最多在 DEBUG 级记录。mail（`deliver`、`mark_sent` 的错误）、config（reload、reconcile 回调）和 events（订阅源的错误）都用它。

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

- 字段名在 `fields::DENIED` 里（`password`、`token`、`code`、`email`、`to`、`from`、`subject`、`path`、`url`、`value` 等，精确匹配）就编译失败，事件、span、`record!` 和简写形式都一样。#294 又加了 `redirect_uri`、`authorization_url`、`origin`、`referer`、`user_agent`、`ip_address`、`display_name`、`preferred_username`、`panic_message`、`cache_key`、`limiter_key`、`dedupe_key`。`template_code`、`error_kind` 这类精确的名字可以用。原始标识符按去掉 `r#` 后的名字比较，所以 `r#token` 和 `token` 一样被拒。`message` 也被拒：它是事件正文，由字符串字面量给出，同名字段会和正文撞在一起。没有逃生口：改成说清楚值是什么的名字（`temp_dir`、`route`、`endpoint_host`）。
- 词表（#294）：`fields::ALIASES` 里的别名编译失败，错误里写出该用的规范名（`kind` → `task_kind`、`attempt_count` → `attempt`、`count` → 复数名词、`user_id` → `account_id`、`target`/`smtp_host` → `endpoint_host`、`duration` → `elapsed_ms` 等）；以 `_secs`、`_seconds` 结尾的字段名编译失败，时长一律是 `<name>_ms`（`u64` 毫秒，用 `aster_forge_utils::numbers::duration_to_u64_millis_saturating` 换算，截断、饱和）；`fields::CLASSIFICATIONS` 里的分类字段（`outcome`、`reason`、`decision`、`error_kind`、`backend`、`operation` 等）不能用 `?`，值取枚举的 `as_str()`。这些检查对所有调用方生效，Forge 和产品都一样，没有豁免（#294 迁移期间的按 crate 豁免名单已删除）。
- 消息带 `{`/`}`、缺消息、用了不支持的语法，都编译失败。
- `Sensitive<T>`：`Debug` 打印 `<redacted>`，没有 `Display`、没有 `Serialize`、没有 `Hash`（否则调用方的 `Hasher` 会拿到原值）、不是字段值，所以 `%secret` 和 `secret = s` 都编译不过，`?secret` 只打印 `<redacted>`。用 `expose()` / `into_inner()` 取值，review 能看到每一处。

`fields` 模块的文档列出共享字段名（`backend`、`endpoint_host`、`operation`、`phase`、`table`、`task_id`、`task_kind`、`attempt`、`outcome`、`error_kind`、`rollback_error`、`*_ms` 等）和永不记录的值。唯一可以记录的配置值是后端主机名 `endpoint_host`：只有主机，不带用户名、密码、路径和查询，取自去掉凭据后的解析结果。

### 级别策略

产品通常以 `info` 运行、不写按 target 的指令，所以 Forge 的每条 INFO 都进运维的默认输出。crate 文档（`lib.rs` 的 Levels、Spans 两节）是完整规则，摘要如下：

| # | 规则 |
| --- | --- |
| P1 | 返回或记录，不两者都做：Forge 返回给调用方的失败（`Err` 或 `ClaimLost`、`Rejected` 这类结果）最多记 DEBUG；WARN/ERROR 只给 Forge 自己吞掉的情况（后台重试、回落、`Drop` 里发现的问题、捕获的 panic、返回主错误时的次要失败）。 |
| P2 | ERROR：Forge 的不变量被破坏或数据有风险，且没有调用方可以告知。 |
| P3 | WARN：降级但继续；原因会按请求、轮询、tick 或行重复时**边沿触发**：第一次失败 WARN，重复 DEBUG，恢复 INFO。 |
| P4 | INFO：运维默认想看的状态变化，每个进程或每次故障 O(1) 次；不记“什么都没发生”（`pending=0`），后面有“X 完成”时不记“开始 X”，不按请求、行、任务、轮询或 tick 记。 |
| P5 | DEBUG：做了什么决定、为什么，带上决定的输入；每个工作单元约 3 条以内。 |
| P6 | TRACE：每次迭代、阶段、语句、探测、轮询；热路径只用 TRACE。 |
| P7 | 新事件从 DEBUG 开始；升到 INFO/WARN 要在 review 里给出 O(1) 或边沿触发的理由。 |

P3 的失败区间由 `FailureEdge` 记录：`failed()` 返回 `FailureRun::Started` 表示一次故障的第一次失败（记 WARN），`FailureRun::Continued` 是重复（记 DEBUG）；`recovered()` 返回 `Recovery::RunEnded` 表示故障后的第一次成功（记 INFO），`Recovery::Unchanged` 表示没有进行中的故障（不记）。级别在调用点由宏决定，`FailureEdge` 只返回这两个枚举。同一个操作的所有调用点共用一个（放进克隆共享的 `Arc` 或 `static`，`new()` 是 `const`），互不相关的操作各用一个。Forge 各 crate 都用它，不再自己写标志位。它没有迟滞：成功会结束故障区间，下一次失败又从头 WARN，所以会振荡的周期操作必须有周期下界（例如 OTLP 导出要求 `interval ≥ 1s`），否则每个振荡周期各产生一条 WARN 和 INFO。

span 的级别取需要它上下文的最严重事件的级别（S1）：框住 INFO 行的 span（如迁移）是 INFO，热路径上每个工作单元的 span（如数据库事务）是 DEBUG 或 TRACE。span 里的事件不重复 span 的字段（S2）；异步代码用 `instrument`，`enter()` 只用于同步代码（S3）；`log` 输出没有真正的 span，每条记录带 span 路径和 `span.field`（S4）。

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
- `LoggingConfig::validate()` 检查其余规则：至少一个输出；输出的 feature 已编译（错误里写明要开哪个 feature）；每种输出（控制台、文件、`log`）最多一个（`DuplicateOutput`）：服务只写一个日志文件，所以不存在两个文件输出互相覆盖或一个的清理删掉另一个的文件的问题；文件路径以 UTF-8 文件名结尾且文件名不以 `.` 结尾；`retention` 只能配合滚动；`targets` 的键是模块路径。
- 产品根配置直接嵌入 `LoggingConfig`，`load_config` 就在加载时跑这些规则，不需要 `aster_forge_config` 的任何 feature（见 [aster_forge_config](/crates/aster_forge_config/#配置段校验契约)）。
- 被拒绝的 `targets` 键和 `RUST_LOG` 指令按位置指出，不回显输入（#307 R3）：`LoggingConfigError::InvalidTarget { position, problem }`（键按排序后的位置，从 1 开始）、`RustLogError::InvalidDirective { position, problem }`（逗号分隔的第几条，从 1 开始，空指令也计数），`problem` 是 `ModulePathProblem` / `DirectiveProblem`。
- 滚动文件名把日期放在主名和扩展名之间：`logs/aster.log` → `logs/aster.2026-12-06.log`（按小时滚动是 `aster.2026-12-06-13.log`，UTC）。清理只删除同一目录下名字恰好是 `<主名>.<日期>.<扩展名>`、且日期按滚动格式能解析的普通文件，保留当前打开的文件（按记录下来的确切文件名排除，无论日期，时钟回拨到更新的文件之后也不会删它），其余按日期取最新的补满 `retention` 个；`aster.backup.log`、`aster.log.bak`、日期非法的文件、子目录和其他目录都不会动。启动时清理一次，之后每次轮转成功后清理，轮转失败时也清理（同时保护当前打开文件和打不开的那个周期文件，权限或磁盘满正是需要腾出空间的时候）。
- 轮转由 Forge 自己做（`output/fmt/rotating.rs`）：每个周期的文件由它自己打开并记下确切路径，文件名和 tracing-appender 0.2.5 的滚动 appender 逐字节相同，所以它以前写的文件照样被识别和清理。到了滚动边界，第一次写入去打开下一个周期的文件；打不开（权限、只读等）就继续写当前文件，每个失败的周期在 stderr 报一次（时钟回拨回到更早的周期不会重复报），之后每次写入都重试（写入在 non-blocking 的后台线程上，失败的 `open` 不拖慢请求线程，问题修好后下一条日志就恢复轮转）；失败期间照常跑清理，但保护当前打开的文件和打不开的那个周期文件，不删它们。带日期的文件如果是符号链接就拒绝打开：它可能指向本输出的另一个带日期文件，清理按名字匹配会把正在写的那个删掉。时钟回拨时继续写当前文件，直到时钟再次越过边界。tracing-appender 自带的滚动和清理都不用：它自己读时钟选文件，打不开新文件时悄悄继续写旧文件；它的清理按前缀和后缀匹配，会误删邻居文件。

## 运行期信号与上界（#900）

`fmt` 输出是后台非阻塞写入（tracing-appender 的 non-blocking 队列，每个输出一条）。队列满或写入失败时，日志本身丢在后台、事件路径上看不见；两条信号补上这个盲区：`LoggingGuard::sink_health()` 的累计计数（feature `fmt`），以及输出出问题时 stderr 上的边沿报告。

| 情况 | 计数（`SinkHealth`，累计、饱和、各输出相加） | stderr 边沿报告（`aster_forge_logging: ` 前缀的纯文本行，无论 `format = "json"`；写入失败不能走订阅器本身） |
| --- | --- | --- |
| 非阻塞队列满（默认 128,000 行缓冲，lossy，丢行不阻塞请求线程） | `dropped_lines` | 第一次观察到丢弃时，由后台写入线程在下一次写或 flush 打一行：`log output "file" dropped lines: the queue is full (capacity 128000), dropped_lines=<当前累计>`（console 是 `"console"`）；之后不再重复，总数看计数。stderr 只在后台写入线程上写，调用日志宏的线程不做任何 I/O（只做原子标记） |
| 输出写或 flush 失败（磁盘满、管道断开等；上游 worker 会吞掉这个错误并丢掉这一行） | `write_errors` | 一段失败的第一条打一行：`writing to the log file "<path>" failed; lines are dropped until it recovers: <error>`（stdout 是 `writing to stdout failed; ...`）；同一段重复失败不再打。恢复只由第一条成功的**写入**触发：`... works again after N failed writes`；成功的 flush 不算恢复（文件的 `flush` 在 Unix 上是空操作，worker 关闭时也会 flush 一次） |

```rust
let guard = aster_forge_logging::Logging::from_config(&config.logging).init(notes)?;
// 健康检查里读累计值：全零健康；变大了就是在丢日志
let health = guard.sink_health();
```

`LoggingGuard::sink_health()` 只在编译了 `fmt` 时存在有意义的计数（无 `fmt` 时恒为零）。`log` 输出把记录交给产品自己的 `log::Log`，它的丢弃和写失败由那个 logger 负责。

**文件上界的取舍（D1，47 2026-12-22 拍板：不做 size 滚动）**：

| 维度 | 上界 | 说明 |
| --- | --- | --- |
| 时间 | `rotation = "hourly" \| "daily"` | 按周期开新文件，UTC |
| 文件数 | `retention`（默认 5 个，或 `"all"`） | 只数文件个数，不看字节 |
| 单文件字节 | **无** | 没有按大小滚动，也没有总量上限；`rotation = "never"` 时连时间上界都没有（且禁止配 `retention`），单个文件无限追加 |
| 缓冲行 | 128,000 | 满时丢行，见 `dropped_lines` |
| 写失败 | — | 见 `write_errors` 和 stderr 边沿报告 |

磁盘上界交给部署：独立分区/磁盘配额，或外部 logrotate。用 `rotation = "never"` 配外部 logrotate 时必须用 `copytruncate`：进程持有已打开的文件（`O_APPEND`），不会按路径重开，rename + create 式的轮转会让进程继续写已改名的旧文件、新文件收不到日志，而且这种丢失不会增加 `sink_health()` 的任何计数；`copytruncate` 在复制与截断之间可能丢少量日志。不想用 `copytruncate` 就用 `rotation = "daily"`/`"hourly"` 加 `retention`，由 Forge 自己滚动。

### 过滤和 `RUST_LOG`

过滤只有 `target=level` 一种语义：默认级别加按模块路径前缀匹配的目标级别，最长匹配优先；不支持 span、字段指令和正则（Q-L3）。

- `RUST_LOG` 有效时**整体替换** `level` 和 `targets`，语法是逗号分隔的 `level` 或 `target=level`，级别不分大小写。没写裸级别时，只记录列出的目标。启动后以 INFO 记一次 "RUST_LOG replaces logging.level and logging.targets"，带 `rust_log` 字段。
- `RUST_LOG` 无效（未知级别、不是模块路径的 target、`a[span]=debug` 这类指令、非 Unicode）时拒绝启动，错误写出出错的那一条（Q-L2）。空白值等同未设置。

## 初始化

```rust
// 产品的加载器把配置和日志初始化之前的启动工作（aster_forge_config 的 config.toml 迁移、生成密钥）返回的说明一起交回
let LoadedConfig { config, notes } = load_config()?;
let _logging = aster_forge_logging::Logging::from_config(&config.logging).init(notes)?;
// 持有 `_logging` 直到进程退出：drop 时冲刷并停止写入线程，冲刷 `log` 目标
```

`init` 必须传入 `StartupNotes`：日志装好之前运行的启动工作（`aster_forge_config` 的 `migrate_config`、`ensure_generated_secrets`）无处记日志，就把给运维的说明（只有 key 和路径，从不含值）按级别（`info`、`warn`）放进收集器交回（#613）：`migrate_config` 返回它，`ensure_generated_secrets` 收下它、在报告里交回（`into_parts()` 同时交出文件内容和它），产品的加载器把它和配置一起返回，`main` 交给 `init`。产品造不出空的收集器：没有 `new()` / `Default`；`StartupNotes` 是 `must_use`，丢掉返回值会警告。只有不做任何配置文件工作的程序（示例、工具）用 `StartupNotes::without_config_file()`，它出现在加载器旁边就是错误。`__from_config_loader()` 是给 `aster_forge_config` 的加载函数用的隐藏构造函数，产品不调用。subscriber 装好后（`RUST_LOG` 那条之后），`init` 按各自级别逐条输出，消息是 "noted before logging started"，正文在 `note` 字段。参数是必填的，所以调用方忘不掉这些说明。事件的 target 是 `aster_forge_logging::startup_notes`。没能到达日志的说明在收集器 drop 时打印到 stderr，每行 `<level>: <text>`，不会丢：`init` 失败、某个命令根本不启动日志，以及被过滤掉的说明（例如 `level = "warn"` 时的 INFO 说明），因为这些说明本来就不是可有可无的。写 stderr 失败时忽略，drop 不会 panic。产品自己的启动说明也可以放进去（`notes.info(..)`、`notes.warn(..)`）；自己输出说明的产品（例如 CLI 的 JSON 输出）和测试用 `take()` 按顺序取走，取走的说明不再输出也不再打印。`std::process::exit` 和 `panic = "abort"` 不运行 drop，会丢掉收集器里还剩的说明：走这些路径之前先把收集器交给 `init` 或取走。

`init` 校验配置段、解析过滤、打开每个输出，先确认没有全局 subscriber，再装 `tracing-log` 桥（只用 `log` 的库，比如 reqwest、rustls，通过它进入同一条总线；`LogTarget::Installed` 时不装，见下文），最后装全局 subscriber。桥装上之后无法卸载，所以在装桥前先查全局 subscriber：已有 subscriber 时 `SubscriberInstalled` 不会留下桥，之后修好环境可以重试；只有在这个检查和 `set_global_default` 之间并发装上 subscriber 时才可能残留桥（服务仍拒绝启动）。以下情况都返回 `LoggingInitError`，服务不应继续启动（Q-L1）：

| 变体 | 情况 |
| --- | --- |
| `Config` | 配置段不合规 |
| `RustLog` | `RUST_LOG` 无效 |
| `File` | 文件或目录无法创建、打开；文本固定为 "cannot open the log file"，路径在 `path` 字段，原因是 `source` |
| `SubscriberInstalled` | 已有全局 tracing subscriber（与已装 `log` logger 同时存在时先报这个） |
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
- 捕获不受 callsite 由哪个线程先注册影响（#375）：`tracing-core` 缓存每个 callsite 的 interest，只登记了一个 dispatcher 时，callsite 首次注册只问注册线程自己的 default，且不持锁，不捕获的线程答出的 "never" 可能在捕获的 dispatcher 重建缓存之后才写入，把 callsite 对捕获藏起来。宏展开在所有构建里都一样，callsite 上没有任何测试钩子（#490）。`CapturedLogs::new` 第一次被调用时登记两个常驻、什么都不捕获的 dispatcher，此后每次注册都在读锁下询问所有 dispatcher；每次 `capture` / `capture_future` 开始前都会重建 interest 缓存，用当前的捕获重新询问每个 callsite，所以捕获之前缓存下来的 "never"（不管来自哪个线程、是宏还是直接的 `tracing` callsite）不会把 callsite 藏起来。剩下的唯一窗口：一次在进程第一次捕获之前就开始、写入又落在某次 capture 调用的重建之后的注册，可能只对那一次调用藏起它的 callsite（需要某个线程在几微秒的临界区里被抢占，跨过捕获的创建和重建）。和原来 callsite 上的钩子相比，直接用 `tracing` 的 callsite 窗口更窄（原来是整个捕获的生命周期），本 crate 宏的 callsite 略宽（原来是关死的）；不加 callsite 钩子要彻底关死，只能靠在 `main` 之前运行的代码。
- 捕获所有级别，所以能证明某个值在 TRACE 也不出现。
- `events()` 给结构化的级别、target、消息、字段和外层 span；`text()` 每个事件一行。
- 测试不需要依赖 `tracing` 或 `tracing-subscriber`。原来的 `aster_forge_test::logs::CapturedLogs`（feature `logs`）已删除（#295 L2），换成这里的 `CapturedLogs::new()`。产品测试的唯一路径是 `aster_forge_logging::test_support::CapturedLogs`（#1001 确认，不在 `aster_forge_test::logs`，也没有第二个 re-export）。
- `text()` 的格式是 `LEVEL target span{field=value}: message field=value`，字符串字段不加引号；错误字段带 `error.sources=[..]`，所以脱敏测试也能看到原因链里的文本。

## 约束

Forge 内部只有这一套日志 API，按“编译器 > clippy > CI”的顺序约束：

- 编译器：除 `aster_forge_logging` 外没有 crate 依赖 `tracing`、`tracing-subscriber`、`log` 等，`tracing::…` 根本解析不了；本 crate 不 re-export 它们。
- clippy：根目录 `clippy.toml` 的 `disallowed-macros` 列出 `tracing` 和 `log` 的事件、span 宏和 `instrument`，但不列门面展开到的 `tracing::event!`、`tracing::span!`、`tracing::enabled!`：clippy 在调用方报告别的 crate 宏展开里的禁用宏，列上它们会让每个门面调用都报错，本 crate 里的 `#[expect]` 也管不到调用方（实测）。workspace lint `print_stdout`、`print_stderr`、`dbg_macro` 为 deny；确实要打印的测试、示例、bench 写 `#[expect(.., reason)]`。
- CI：`scripts/ci/check-logging-deps.py` 用 `cargo metadata` 拒绝本 crate 以外的直接日志依赖（dev-dependency 也算，例外要写明为什么 `CapturedLogs` 不够用）、在普通依赖上选输出或 `test-support`、任何地方打开 `tracing/log-always`，以及本 crate 以外的源码里出现 `aster_forge_logging::__`。

产品不受 Forge 的 clippy 配置约束。建议产品也只通过 `aster_forge_logging` 记日志：去掉自己的 `tracing` 依赖，把同样的 `disallowed-macros` 和三个 print lint 加到自己的 clippy 配置里（后续由 aster-automation 的共享契约下发）。

## 参考项目

- AsterDrive：容器部署和运维文档里的日志配置，接入时要换成新的配置段形状。
- AsterYggdrasil：轻量服务启动链路里如何保存 logging guard。

本地日志接入不等于 traces：OTLP logs 输出和 trace_id/span_id 关联由 [#45](https://github.com/AsterCommunity/AsterForge/issues/45) 跟踪。
