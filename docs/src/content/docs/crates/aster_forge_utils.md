---
title: "aster_forge_utils"
---

> API 参考：[docs.rs/aster_forge_utils](https://docs.rs/aster_forge_utils)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_utils` 收纳低依赖、产品无关的小工具。它不是杂物间，只有确实跨项目重复、且不属于更具体 crate 的 helper 才应该放进来。

## 适用场景

- boolean-like 字符串解析。
- Gravatar hash 和 URL 拼接。
- best-effort 临时文件和目录清理。
- HTML 和 inline script 占位符 escaping。
- 单段 HTTP byte range 解析与 representation-relative 区间计算。
- HTTP date 和条件请求 ETag 比较。
- UUID 和 token 生成。
- 网络地址和 trusted proxy 解析。
- 安全数值转换。
- 路径渲染和运行时临时目录路径。
- RAII 临时文件/目录清理。
- UTF-8 安全截断和字符数量统计。
- URL 解析、origin/base URL 规范化。
- public-site origin 列表解析和 origin/path 拼接。
- 不可信 XML 的非递归结构校验、嵌套深度限制和 DTD/ENTITY 拒绝。
- 指数退避的纯机械计算和随机抖动；重试条件、取消、日志与业务状态仍由调用方负责。
- Forge 唯一的墙钟来源 `time::TimeSource`（只实现，经 `aster_forge_db::clock::Clock` 读），以及 store 写入时间戳前的共享校验 `time::storable`。

不适合放在这里的内容：

- 产品配置结构。
- 运行时设置的声明、写入检查和读取，应该用 `aster_forge_config::system::ConfigKey`。
- 文件名校验，应该用 `aster_forge_validation`。
- object key 校验，应该用 `aster_forge_storage_core`。
- API pagination，应该用 `aster_forge_api`。

## Cargo 接入

```toml
[dependencies]
aster_forge_utils = { git = "https://github.com/AsterCommunity/AsterForge" }
```

feature：

- `serde`：为 `reverse_dns::ReverseDns` 和 `idempotency_key::IdempotencyKey` 提供序列化，反序列化时同样校验。
- `test-support`（仅测试）：`time::ManualClock`。只在 `[dev-dependencies]` 里打开，不要放进 `[dependencies]`。

退避模块默认可用，使用 `rand` 生成抖动；需要可重复测试时使用
确定性的 `apply_jitter`。

## 模块

### avatar

主要 API：

- `gravatar_hash(email)`
- `gravatar_url(email, size, base_url)`
- `DEFAULT_GRAVATAR_BASE_URL`
- `GravatarBaseUrl`（#512）

`gravatar_hash` 会 trim、lowercase 邮箱后计算 Gravatar 使用的 MD5 hex。`gravatar_url`
拼出 Aster 服务当前统一使用的公开 URL 形状：`{base}/{hash}?d=identicon&s={size}&r=g`。

`GravatarBaseUrl` 是 Gravatar base URL 设置的类型：空值是 `DEFAULT_GRAVATAR_BASE_URL`（也是 `Default`），非空值必须是没有 query/fragment 的 HTTP(S) base URL，存储时去掉尾部斜杠，失败返回
`UtilsError::InvalidUrl { field: "gravatar_base_url", .. }`。产品把设置声明成 `aster_forge_config::system::ConfigKey<GravatarBaseUrl>`（`SettingValue` 实现在 `aster_forge_config` 里，和 `Bounded` 一样），保存和读取都按这个类型；存储形式和原来的 normalizer 一样，已有的行原样能解析。原来的 `normalize_gravatar_base_url_config_value` 和宽松读取 `gravatar_base_url_or_default` 已删除（#512）：存储的值解析不了时按 #478 的规则拒绝启动，而不是退回默认值。

产品侧仍然负责配置 key、用户头像来源策略、上传头像路由、缓存头、可用尺寸，以及是否启用 Gravatar。

### setting

规则写在类型里的设置（#475、#478）。配置值在加载或保存时解析成这个类型，不合规时返回 `SettingError`：`Display` 写明设置名和规则，从不包含被拒的文本；`is_for::<S>()` 按类型判断是哪个设置（`S` 是设置类型本身：`Bounded<…>`、auth 的 `TokenLifetime`、`Switch`、`FiniteF32`，由密封的 `Setting` trait 限定）。

- `Bounded<B: Bounds>`：范围内的整数。范围和名字由一个标记类型给出（`impl Bounds { MIN, MAX, NAME }`，再选 `DurationBounds` 或 `CountBounds`）。常量用 `secs::<N>()`（时长）或 `new::<N>()`（数量）构造，越界编译不过；配置值用 `FromStr`（十进制，忽略首尾空白）、`TryFrom<u64>` 或 serde（feature `serde`）。`as_secs()` 是 u64 秒数；`get::<T>()` 按任意装得下整个范围的整数类型读取，装不下的编译不过（compile_fail doctest）；时长设置的 `widen::<C>()` 把值当作范围更宽的另一个时长设置（例如注册窗口当作链接寿命，auth #827；只能时长到时长），目标范围装不下源范围的编译不过（同样是 const 检查，在构建、测试或 doctest 时报，`cargo check` 不报；compile_fail doctest）。Forge 自带 `Positive`（1 起）和 `NonNegative`（0 起）两个范围；auth 的 `TokenLifetime` 等是同一个类型加 auth 的标记。
- `FiniteF32`：有限的 `f32`，拒绝无穷大和 NaN。内置默认值写成常量 `FiniteF32::constant(11.5)`：放在 `const` 项（或 `const { }` 块）里，非有限值编译不过（写在运行时才调用的 `const fn` 里时要包一层 `const { }`）；运行时得到的值用 `TryFrom<f32>` 或 `parse`。
- `Switch`：开关，接受 `true`/`1`/`yes`/`on` 和 `false`/`0`/`no`/`off`（不分大小写，忽略首尾空白），写回 `true` 或 `false`。只接受 `true`/`false` 的设置直接用 `bool`。原来的 `bool_like::parse_bool_like` 已删除，用 `Switch`。

运行时设置声明成 `aster_forge_config::system::ConfigKey<T>`，用这些类型读取，保存时按同一个类型检查并规范化（#512）。

### csv

主要 API：

- `write_record(&mut Vec<u8>, cells)`：追加一条记录（字段用 `,` 分隔，以 CRLF 结尾）。
- `CsvCell`：`Empty`、`Text(Cow<str>)`、`Integer(i64)`；`&str`、`String`、`i64` 和 `Option<_>`（`None` 是空单元格）都能 `into()`。
- `ByteOrderMark { Omit, Utf8 }` 和 `UTF8_BOM`：文件开头是否带 UTF-8 BOM，由导出方选择。

服务端导出的 CSV 通常会在电子表格里打开，攻击者控制的值（用户名、user-agent、文件名）以公式字符开头时会被当成公式执行（[OWASP CSV Injection](https://owasp.org/www-community/attacks/CSV_Injection)）。产品导出的每一个 CSV 都用这一个编码器：

- 文本单元格一律中和：首字符是 `=`、`+`、`-`、`@`、Tab、CR、LF 或全角 `＝＋－＠`，或者这些字符前面只有空白时，加前缀 `'`。整数单元格不中和（`-5` 是数据，不是公式）。没有写入未中和文本的办法，列不会忘记中和。
- 按 [RFC 4180](https://www.rfc-editor.org/rfc/rfc4180) 第 2 节加引号：含 `,`、`"`、CR、LF 的字段放进双引号、内部 `"` 双写，所以值里的 `,` 或 `"` 不会为 RFC 4180 读取方开出新单元格（OWASP 描述的分隔符绕过）。
- 只有一个空字段的记录写成 `""`，否则空行会被读成没有记录。
- 编码固定 UTF-8；`write_record` 从不写 BOM。

保证的前提是读取方按文件本来的格式（逗号分隔的 RFC 4180）解析。按别的分隔符分列的读取方（按 `;` 或 Tab 分列的区域设置）会把单元格边界放到值的中间，逐单元格的编码除非改写值本身，否则无法中和；给含 `;` 的字段加引号也没用，因为引号这时不在那个读取方的字段开头。响应用 `text/csv` 返回，电子表格会按逗号分隔打开。OWASP 也指出：运维人员在 Excel 里另存再打开之后，没有哪种编码还能保证安全；这里保护的是导出时的文件。审计日志的导出见 `aster_forge_audit` 的 `AuditLogStore::export_csv`，它用的就是这个编码器。

### backoff

主要 API：

- `exponential_delay(initial_delay, retry_index)`：按 0-based 索引计算未封顶的指数延迟，使用饱和加法。
- `cap_delay(delay, max_delay)`：应用硬上限。
- `apply_jitter(delay, percent)`：应用确定性的百分比，适合测试和明确的策略组合。
- `randomized_jitter(delay, min_percent, max_percent)`：在包含边界内采样百分比并应用抖动。

这些函数只处理时间算术。数据库重试、配置订阅重连和事务重试可以复用它们，但必须在
产品或领域 crate 中保留各自的 retryability、sleep/shutdown、attempt 起点、cap/jitter
顺序、稳定连接重置和观测语义。不要把它们包装成一个会吞掉这些差异的万能 retry runner。

### fs

主要 API：

- `cleanup_temp_file(path)`
- `cleanup_temp_dir(path)`
- `cleanup_runtime_temp_root(temp_root)`

这些 helper 面向临时文件和临时目录的 best-effort 清理：缺失文件/目录会被忽略，其他失败记录
warn 日志但不返回错误。`cleanup_temp_dir` 会对 `DirectoryNotEmpty` 做短暂重试，覆盖 macOS
Spotlight/Finder 或文件监听器在删除过程中短暂写入目录的情况。

不要把它们用于需要事务语义、用户可见错误或存储驱动一致性的删除操作；那些场景应该保留产品侧
显式错误处理。

### html

主要 API：

- `escape_html(value)`
- `escape_script_json(value)`

`escape_html` 用于把普通文本插入已经存在的 HTML text/attribute 占位符，例如后端渲染
`index.html` 里的标题、图标 URL、CSP meta 和 CSRF token 名称。它会转义 `&`、`"`、`'`、
`<`、`>`。

`escape_script_json` 用于 JSON 序列化之后、插入 inline `<script>` 之前的二次 escaping。
它会转义 HTML parser 相关字符和 JavaScript 行分隔符，避免 `</script>` 这类文本打断脚本块。

这两个 helper 不是富文本 sanitizer。用户提交的 HTML 是否允许、如何过滤标签和属性，仍然是产品
安全策略。

### id

主要 API：

- `new_uuid()`
- `new_short_token()`
- `UniqueUuidAttempt<T>`
- `UNIQUE_UUID_MAX_ATTEMPTS`
- `RuntimeId`（`RuntimeId::generate()`）、`RuntimeIdError`

唯一 UUID 生成流程通过 `UniqueUuidAttempt` 把“候选冲突”和“成功结果”表达出来。产品侧决定冲突如何查询数据库。

`RuntimeId` 是进程级的 runtime 实例 id（`runtime-` 加 32 位小写十六进制）。`RuntimeId::generate()` 是唯一的生成器：进程启动时调用一次，把同一个值交给所有记录“哪个实例做了这件事”的地方：runtime lease 的 owner（`RuntimeLeaseConfig`）、`LeasedScheduledRuntimeConfig` 的 lease 和 scheduled task claim、邮件 outbox 的 `claimed_by`（`MailOutboxStore::connect(&ready, instance)`）。config sync 的通知用同一个值：`build_config_sync_runtime(cfg, namespace, instance)` 收 `RuntimeId`（#613），`ConfigReloadMessage::origin_runtime_id` 也是 `RuntimeId`。`RuntimeId::parse` 校验外部输入的格式（恰好 `RuntimeId::BYTES` = 40 字节），错误 `RuntimeIdError` 不回显输入。

### idempotency_key

`IdempotencyKey` 是调用方给一次逻辑创建的身份（#232）：store 把它存进唯一列，同一个 key 的重复创建返回已有的行而不是再写一行（审计、邮件 outbox、任务入队）。格式和上限只在这里写一份，所有表存的是同一种 key；key 标识一次逻辑事件，不是内容摘要，也不是每次尝试的新值。

- 规则：1 到 `IdempotencyKey::MAX_BYTES`（191）字节，这是 `MySQL` `utf8mb4` 唯一索引能覆盖的最长值，三个后端都能对整个 key 建索引；只允许不含空格的可打印 ASCII（`!` 到 `~`）。ASCII 让字节上限等于 `varchar` 按字符计的上限；不含空白和控制字符，所以没有 PostgreSQL 文本存不了的 NUL，也没有会被补空格排序规则忽略的结尾空格。长度最先检查，超长输入不会被逐字节扫描。
- 只能经校验构造：`IdempotencyKey::parse(&str)`（输入先借用校验，通过后才复制，非法输入不分配），失败返回 `IdempotencyKeyError`（`Empty`、`TooLong { max_bytes }`、`InvalidCharacter`），从不包含输入本身。key 是运行时的值，没有 `const` 构造。
- `IdempotencyKey::mint()` 为没有稳定产品 id 的一次事件生成新 key（随机 UUID v4）；每个事件调用一次并随事件保存，每次重试复用它，绝不能每次尝试重新生成（每次尝试都是新事件）。`AuditWriter::record` 在接纳一条尽力而为的审计时替你调用它一次。
- 表按字节比较 key：用 `aster_forge_db_migration::ddl::binary_key` 建列（MySQL 上是 `utf8mb4_0900_bin`、`NO PAD`），不能放在大小写或重音不敏感的排序规则下，否则两个不同的 key 会被当成同一个。
- `as_str()`、`into_string()`、`Display`。

```rust
use aster_forge_utils::idempotency_key::IdempotencyKey;

let key = IdempotencyKey::parse(request_id)?;
let fresh = IdempotencyKey::mint(); // one event without a stable id of its own
```

### http_range

主要 API：

- `parse_single_byte_range(raw, total_size)`
- `HttpByteRange`
- `HttpRangeError`

该模块只处理 transport-neutral 的单段 `bytes=` range：支持 bounded、open-ended 和 suffix
形式，按 representation 长度截断越界 end，并明确区分非法 unit、多段 range、数字错误、空
representation 和 unsatisfiable range。它不决定 HTTP 状态码，也不打开 storage stream；REST、
WebDAV 或内部传输协议应在自己的响应边界映射错误和选择读取方式。

### http_validators

主要 API：

- `try_format_http_date(time)`
- `validate_http_date(time)`
- `parse_http_date(value)`
- `http_date_epoch_seconds(time)`
- `try_format_entity_tag(value)`
- `if_match_header_matches(raw, resource, current_etag)`、`if_none_match_header_matches(raw, resource, current_etag)`：`resource` 是 `Existence::{Exists, Missing}`，结果是 `EtagMatch::{Matched, NotMatched}`
- `if_match_headers_match`、`if_none_match_headers_match`：同上，作用于整个 `HeaderMap`；没有该 header 时返回 `None`
- `if_match_headers_strength`：`IfMatchStrength::{StrongTag, NoStrongTag}`，没有 `If-Match` 时返回 `None`

该模块实现 transport-neutral 的 HTTP conditional request 基础语义：`If-Match` 使用强
ETag 比较，`If-None-Match` 使用弱比较，二者都支持 `*`；有界空成员会被忽略，零成员
列表不匹配任何当前 ETag。实现不依赖 Actix/Axum；产品负责把 `HttpValidatorError` 映射为 REST、WebDAV、
WOPI 或其他协议所需的状态码和响应体。

### net

主要 API：

- `is_loopback_host(host)`
- `TrustedProxies::parse(entries)` / `TrustedProxies::contains(ip)`
- `TrustedProxyError`
- `TrustedProxies::client_address(peer, forwarded_for) -> ClientAddress`：唯一的解析入口，`peer` 必须是连接的对端，从不来自 header；产品不直接调用，由 `aster_forge_middleware::client_ip` 的中间件每个请求调用一次（#735）
- `ClientAddress`：解析出的客户端地址，`ip()` 取地址；`Debug` 不显示地址；审计行写 `ip().to_string()`
- `TrustedProxies::warn_untrusted_forwarding(peer, header_names)`：`aster_forge_middleware::client_ip` 的诊断钩子，产品不直接调用。不是可信代理的直连 peer 带了转发 header 时记一条 WARN，只记 header 名和 peer 的类别（`peer_scope`、`peer_ip_version`），从不记地址或 header 值；同一个列表及其克隆只记一次（#858）。`TrustedProxies` 的相等只比较条目

适合反向代理、真实客户端 IP 和 loopback http 判断。产品侧仍要决定 trusted proxy 配置来源。

`TrustedProxies` 是校验过的可信代理列表，每个条目是 CIDR 网段（`10.0.0.0/8`）、单个 IP
（`192.0.2.1`）或关键字 `private`，条目不 trim。只能经 `parse` 或反序列化（feature `serde`，从字符串数组）构造，
默认值不信任任何代理。任何一个条目为空或不是地址都会拒绝整个列表，返回 `TrustedProxyError`
（`Empty` / `InvalidNetwork` / `InvalidAddress` / `Ipv4Mapped` / `CoveredByPreset`，带从 1 开始的位置，不带条目原文），不会跳过。
IPv4 映射的 IPv6 地址（`::ffff:10.0.0.5`）一律按它映射的 IPv4 地址比较和返回（#748）：双栈监听把 IPv4 的
peer 和代理报告成这种形式，规范化之后才能匹配 IPv4 条目，`ClientAddress` 也不随监听的 socket 变化。所以
落在 `::ffff:0:0/96` 里的条目永远匹配不到，解析时以 `Ipv4Mapped` 拒绝，要写成 IPv4（`10.0.0.5`、
`10.0.0.0/8`）；覆盖范围更大的 IPv6 网段（如 `::/0`）照常接受。产品把配置字段
声明为 `TrustedProxies`，非法条目在加载配置时就让服务拒绝启动；否则一个拼错的 CIDR 会让该代理后面的
所有客户端都被识别为代理自身地址，共用一个限流桶和审计 IP。序列化时单地址网段写回裸地址。

关键字 `private`（#1022）展开为 RFC 1918（`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`）、
RFC 6598 共享地址（`100.64.0.0/10`，CGNAT 与平台转发面，如 Railway 边缘）和 RFC 4193 唯一本地地址
（`fc00::/7`）。它是 opt-in 的：默认仍不信任任何代理；列表可以和 `private` 未覆盖的网段混写，但不能重复
`private`，也不能再写落在预设内的网段或地址——`private` 直接放在第一位时重复条目返回
`TrustedProxyError::CoveredByPreset { position }`。序列化写出的是展开后的五个网段，不是关键字。
安全边界：列表里的对端可以设置 `X-Forwarded-For`、`X-Forwarded-Proto` 和 `X-Forwarded-Host`。所以
`private` 只适用于监听端口只能经运维自己的代理到达的部署（平台转发面、项目隔离的私网）；在共享
LAN / 共享 VPC / 多租户集群里，同私网内不可信的对端能直连端口并伪造这些 header，这类部署必须逐个列出
代理地址。

### numbers

提供 `i64_to_usize`、`u64_to_i64`、`calc_total_chunks` 等检查转换。字段名参数是 `&'static str`，失败返回
`UtilsError::InvalidNumber { field, problem: NumberProblem }`，不带被转换的数值。不要在产品里用裸 `as` 处理外部输入和数据库值，容易溢出或静默截断。

### paths

提供：

- `join_path`
- `normalize_path`
- `resolve_config_relative_path`
- `resolve_config_relative_sqlite_url`
- `runtime_temp_dir`
- `runtime_temp_file_path`

这些函数处理的是运行时路径，不负责 object storage key 安全。临时目录下的文件路径直接用
`join_path(temp_dir, name)`，没有单独的别名。领域自己的目录布局不放在这里：任务临时目录
（`task_temp_dir`，每次尝试的目录是 `TaskContext::temp_dir()`）属于 `aster_forge_tasks`，上传会话的分片目录由产品自己用
`join_path` 拼（#183）。

### reverse_dns

`ReverseDns` 是反向域名标识符（`com.astercosm.forge.audit`），用于 metrics profile namespace、Forge 领域名、产品
插件 id 等。没有哪个领域 crate 天然拥有这种格式，所以规则只在这里写一份，调用方不再各自手写检查。

- 规则：至少 2 段，以 `.` 分隔，不能有空段（因此没有前导、结尾或连续的 `.`）；每段以小写 ASCII 字母开头，只含
  `[a-z0-9_-]`，不以 `-` 结尾，最长 63 字节（DNS label 上限）；总长最多 128 字节。总长最先检查，超长输入不会被逐字节扫描。
- 只能经校验构造：`ReverseDns::new(&'static str)` 是 `const fn`，非法字面量写在 `const` 里直接编译失败（运行时
  调用会 panic）；运行时的值（配置、数据库、插件清单）用 `ReverseDns::parse`，失败返回 `ReverseDnsError`。没有
  不校验的构造方式。
- `ReverseDnsError` 说明违反的规则和段的位置（从 1 开始），从不包含输入本身；可以转换成 `UtilsError::ReverseDns`（`From`，它是 source）。
- `as_str()`、`segments()`（从最泛的一段开始）、`Display`；`is_within(&namespace)` 按整段比较前缀：
  `com.astercosm.forge.audit` 在 `com.astercosm.forge` 之内，`com.astercosm.forgery` 不在；一个值也在它自己之内。

```rust
use aster_forge_utils::reverse_dns::ReverseDns;

const FORGE: ReverseDns = ReverseDns::new("com.astercosm.forge");
let audit = ReverseDns::parse("com.astercosm.forge.audit")?;
assert!(audit.is_within(&FORGE));
```

### raii

`TempFileGuard` 和 `TempDirGuard` 用于测试或临时流程失败时自动清理。长期资源生命周期不要靠 RAII guard 偷偷控制，产品服务应该显式管理。

### text

`text::FreeText` 是 store 写自由文本列的唯一入口（#713）：

- `FreeText::chars(text, n)`：按字符数截断（`varchar(n)` 列）；
- `FreeText::bytes(text, n)`：按 UTF-8 字节截断（MySQL `text`/`mediumtext` 列）；
- 两者都把 NUL 换成 U+FFFD（PostgreSQL 的文本列拒绝 NUL，MySQL 和 SQLite 会存进去；这里统一替换，所以同一个值在各后端读出来一样），只在字符边界截断，从不拒绝；
- `original_len()`：文本被改过（替换了 NUL 或截断了）时返回原长度（单位与上限一致：字符或字节），没改过是 `None`，供需要记录截断元数据的 store 使用（审计的 `AuditLogTruncation`）。

调用方：task store（#695）、邮件 outbox 的 `last_error`（`MailOutboxRetryPolicy::truncate_error`）、审计的 entity name / IP / user agent / details、external auth 的 provider 快照（显示名、用户名）。参与比较的列（键、查询过滤的码）不是自由文本，store 在边界上拒绝坏值，不改写。

### time

Forge 唯一的墙钟来源（#219）。`TimeSource` 只被**实现**（`SystemClock`、测试的 `ManualClock`），不被直接读：Forge 和产品一律经 `aster_forge_db::clock::Clock` 读时间（#404）。`Clock` 只有两种读法：`now(&held)` 要求锁见证（锁之后读，D1），`now_unlocked(WaitBound)` 写明这次读数之前没有锁、之后的语句可能等什么。产品在启动时用 `Clock::new(time_source.clone())` 建一个句柄，克隆一份传给生成 `ForgeReady` 的调用（`run_product_migrations` 或 `SchemaPreflight::new`；没有默认时钟，#445；store 构造时经 `Verified::into_parts()` 拿到它），另一份留给自己读，整个进程读同一个来源。

- **store**（auth 的 MFA、验证 token、冷却，mail，audit，external_auth 的身份与登录流程表，config，runtime 租约，tasks 的 scheduled task 表）：方法不接收时钟参数，请求里也不带 `now`。
- **产品实现的 trait**（tasks 的认领、heartbeat、重试/失败，auth 的 refresh 轮换）：Forge 只给时长（`LeaseTtl`、`retry_delay`），从不给读数；实现在自己的锁之后用自己的 `Clock` 读（见 `aster_forge_tasks`、`aster_forge_auth` 文档）。
- **五处有文档的豁免**直接读 `TimeSource`，各带 `#[expect(clippy::disallowed_methods, reason = "exemption N of #404 ...")]`：`Clock` 自己的那一次读取；auth 的 `unix_seconds`（JWT 与登录退避：验 token 和退避都不碰数据库，读数之前没有数据库锁）；cache 内存 GCRA 的 `acquire`（在自己的桶互斥锁之后读）；OTLP 导出器的“最近一次成功”诊断时间（只给运维看，不存储不比较）；config 迁移备份文件名里的时间（`migrate_config(.., &dyn TimeSource)`，数据库存在之前读，只是文件名）。所以 JWT（`JwtSigner::new` / `JwtVerifier::new`）、登录退避（`LoginBackoff::new`）和 GCRA（`GcraLimiter::new`）在唯一的构造函数里接收 `Arc<dyn TimeSource>`，没有自己建 `SystemClock` 的默认构造（#443）：产品把建 `Clock` 用的同一个来源传给它们，测试的 `ManualClock` 因此同时驱动 store、登录退避、JWT 过期和本地限流。持有 `Clock` 的代码用 `Clock::time_source()` 交出它包裹的来源（#988），不必另存一个 `Arc`：

```rust
use std::sync::Arc;
use aster_forge_db::clock::Clock;
use aster_forge_utils::time::SystemClock;

// 启动时建一次：测试换成 Arc::new(manual.clone())。
let clock = Clock::new(Arc::new(SystemClock));
let ready = run_product_migrations::<Migrator>(&db, forge, &lock, clock.clone()).await?;
let limiter = GcraLimiter::new(cache.clone(), cfg.rate_limit.redis_eviction, clock.time_source()).await?;
let backoff = LoginBackoff::new(cache, limiter.clone(), ReverseDns::new("com.example.product.login"), policy, clock.time_source());
let verifier = JwtVerifier::new(key, jwt_policy, JwtLeeway::secs::<0>(), clock.time_source());
let tokens = SessionTokens::new(verifier.clone())?; // signs with the verifier's key and domain
```

**直接读系统时钟和时间来源由 clippy 拒绝**（#273、#404）：共享 clippy 契约（aster-automation `contracts/clippy-disallowed-methods.json`）禁止 `chrono::Utc::now`、`chrono::Local::now`、`std::time::SystemTime::now`（门槛 `aster_forge_utils` `0.1.0-beta.1`）和 `aster_forge_utils::time::TimeSource::now`（门槛 `aster_forge_db` `0.1.0-beta.1`，产品没有豁免）。Forge 里只有 `SystemClock` 的实现（和对照它的测试）带 `#[expect(clippy::disallowed_methods, reason = "...")]`；`aster_forge_panic` 默认的崩溃报告时间戳也保留一个（给人看的文本，产品可用 `PanicHookConfig::with_timestamp` 换掉）。需要唯一名字的地方（临时文件、临时目录、multipart boundary）用随机 UUID，不用时间。产品锁到 `aster_forge_utils >= 0.1.0-beta.1` 后经同步收到同样的条目。

各 crate 原来的 `aster_forge_auth::Clock`、`GcraClock`、`MailOutboxClock` 已删除，没有别名。

主要 API：

- `trait TimeSource: Send + Sync { fn now(&self) -> DateTime<Utc>; }`：只实现，读时间用 `aster_forge_db::clock::Clock`。
- `SystemClock`：读系统时钟，生产传它。系统时间超出 chrono 范围时饱和到 `MIN_UTC`/`MAX_UTC`；早于 1970 的时间照实返回，不会像 `Utc::now()` 那样 panic。
- `ManualClock`（`test-support`）：测试手动设置和移动的时钟，clone 之间共享时间。`new(at)`、`set(at)`、`advance(TimeDelta)`；`advance` 接受负值，用来模拟时钟往回跳。测试保留一个 clone 来移动时间，另一个包进 `Clock::new(Arc::new(manual.clone()))` 交给被测代码，期望的时间也经这个 `Clock` 读（`now_unlocked(WaitBound::NoLock)`）。
- `storable(at) -> Result<DateTime<Utc>, TimestampProblem>`：store 写入不是直接来自读数的时间（产品传入的时间，或由读数推出的时间如 `now + ttl`）之前的唯一校验，所有 store 共用。
- 读数的存储形式（原 `stored_now`，#404 起是 `aster_forge_db::clock::Clock` 的私有部分）：对读数做 `storable`，再拒绝早于 Unix epoch 的读数（`BeforeUnixEpoch`：store 用 epoch 标记从未用过或已过期的行，TOTP 按 Unix 秒计步）。`now` / `now_unlocked` 的读数有问题时，store 把它映射成自己的 `Clock` 错误；刚插入的行由 `Inserted::stamp` 读时钟，这时**行已经写入**，失败是 `StampError`，store 把它包成 `SystemConfigStoreError::AfterInsert`、`ExternalAuthStoreError::AfterInsert`，不是 `Clock`，调用方必须回滚事务（硬要提交，行保留 epoch 占位时间，已过期）。
- `LATEST_STORABLE`：`storable` 接受的最晚时间 `9999-12-31T23:59:59.499999Z`；由读数推出、可以封顶的时间（mail 的 claim 截止时间、retry 时间）封顶在这里。

**`TimeSource` 的保证**（写在 trait 上，`SystemClock` 和 `ManualClock` 都遵守，产品自己的实现也必须遵守）：

- 读数**截断到整微秒**，这是三个后端都能保存的精度（MySQL `datetime(6)`、PostgreSQL `timestamptz`；SQLite 会保留纳秒），写入后读回的值与写入的值相等；
- **不返回闰秒**（chrono 的 `23:59:60`：SQLite 原样保存，PostgreSQL 存成下一秒，MySQL 拒绝）。落在闰秒内的读数停在 `23:59:59.999999`：时间仍然向前，并留在同一秒内；往回停而不是进到下一秒，读数就不会跑到它代表的时刻前面。
- 读数**不单调**：墙钟可能往回走。它只用于要记录、要和已记录值比较的时间戳；度量耗时、超时、间隔、退避一律用单调时钟（`std::time::Instant` 或 `tokio::time`）。已存储时间戳与读数的差可能为负，必须饱和或钳制，不能交给遇到负值会 panic 或回绕的代码（`Duration::from_*`、`rand` 区间、无符号转换）。
- 读的一方拿到锁之后再读，`now` 必须立即返回，不能等待它所服务的那次操作。

`storable` 的规则：截断到微秒；闰秒拒绝（`TimestampProblem::LeapSecond`：它不是 Forge 自己的读数，store 判断不了调用方指的是哪一秒）；范围 `1000-01-01T00:00:00Z` 到 `LATEST_STORABLE`（`9999-12-31T23:59:59.499999Z`），即 [MySQL 文档写明的 `DATETIME` 范围](https://dev.mysql.com/doc/refman/8.4/en/datetime.html)（三个后端中最严格的；MySQL 8.4 实际能读回 `.999999`，但文档没有保证），也是 SQLite 文本排序正确的范围（`BeforeYear1000` / `AfterYear9999`）。store 把问题包进自己的错误（请求字段是 `InvalidEntry { field, problem }`），写入返回值。

秒级的 crate 在自己的边界转换并写明：auth 的 JWT 和登录退避向下取整为整秒，MFA 的 TOTP 步数按读数的整秒计（存的时间仍是微秒），冷却的 `retry_after` 向上取整为整秒，时钟早于 Unix epoch 时 JWT 返回 `InvalidPolicy`、登录退避放行；GCRA 以整微秒计算，读数早于 epoch 或晚于约 2112 年时返回 `GcraError::ClockOutOfRange`。

部署要求（NTP、闰秒抹平、实例间偏差远小于最短 TTL）见[部署时钟](/guide/deployment-clock/)。

### json

`JsonCodecError` 包装一个 `serde_json::Error`。serde_json 的错误文本会引用它拒绝的数据（`invalid type: string "…"`），
所以保存它作为错误 source 的 crate（tasks 的 payload/result、config 的 reload 消息）都用这个 newtype：`Display` 和 `Debug`
只显示方向（`JsonCodecError::encode` / `decode`）、`category()`（syntax、data、end-of-input、I/O）和 `line()`/`column()`，
没有 `source()`；原始错误只能经 `serde_error()` 取，文档写明不要记日志（#307 R4）。

### url

主要 API：

- `parse_url`
- `has_http_scheme`
- `normalize_http_base_url`
- `normalize_origin(origin, OriginWildcard::{Allowed, Refused})`
- `PublicSiteOrigins`（#512），`PublicSiteOrigins::for_request(RequestOrigin) -> Option<PublicOrigin>`（#737），`PublicSiteOrigins::contains(&str)`、`PublicSiteOrigins::scheme_for(&RequestOrigin)`、`RequestOrigin::is(&str)`、`RequestOrigin::scheme()`（#734），`TryFrom<Vec<String>>`（#976；规范化、去重和去空项的规则与 `FromStr` 相同，空列表合法）
- `join_origin_and_path`
- `url_with_credentials`

适合 external auth callback、CORS origin、公开 base URL 等配置规范化。`PublicSiteOrigins` 是公开站点 origin 列表设置的类型：JSON 字符串数组，逐项规范化、按给出顺序去重、去掉空项，拒绝通配符和带路径的值，存储为紧凑 JSON，和原来的 `normalize_public_site_origins_config_value` 写的一样；产品声明成 `ConfigKey<PublicSiteOrigins>`。`for_request(&RequestOrigin)` 取请求源站命中的那个已配置 origin（默认端口和不写端口视为相同），没命中就取第一个，没配置时是 `None`；`RequestOrigin` 只由 `TrustedProxies::request_origin(peer, OriginFields { scheme, host, forwarded_proto, forwarded_host })` 产生（`scheme` 是 `net::Scheme::{Http, Https}`，监听器说的协议；转发字段只认可信代理，取最后一项），客户端地址中间件每个请求调一次并存进 extensions；答案总是配置里的某一项，伪造的 `Host` 不会被回显（#737，替代原来的 `public_site_origin_for_request`）。`PublicOrigin` 只由它产生，是邮件链接指向的 origin；接受 `http://`（运维的部署选择，比如局域网，落地页的 POST 这时明文传 token，风险由部署承担）。`RequestOrigin` 分开存连接（或可信代理）给的 scheme 和 `scheme://host` 源站：`Host` 缺失或解析不了时没有源站，scheme 仍在。它的 `Host` 是客户端选的（DNS rebinding 能让 `Origin` 和 `Host` 一致），所以它只用来在已配置的源站里挑选、决定这个响应自己的样子，从不单独作为放行依据（#734）：`RequestOrigin::is(origin)` 只比较（默认端口等于不写），只有 `aster_forge_auth` 的来源校验在还没配置公开地址时用它；`RequestOrigin::scheme()` 是请求的 scheme（`http`/`https` 以外的转发值是 `None`）。`PublicSiteOrigins::contains(origin)` 判断一个 origin 是否是已配置的某一项（默认端口等于不写），是 `aster_forge_auth` 来源校验的信任集合，也是 `aster_forge_middleware` CORS 的同源放行；**`contains` 与 `RequestOrigin::is` 的入参必须是已归一化的 `Origin` 头形态**（`normalize_origin` 输出的 `scheme://authority`，scheme 和 host 小写、无路径）；它们只剥默认端口再比较，不解析、不小写化入参，带大写或尾斜杠的原始字符串不会命中（调用方先归一化）。`PublicSiteOrigins::scheme_for(&request)` 给出请求所在主机（含端口）的已配置源站的 scheme：请求自己的源站配置了就用它，否则用同一主机配置的另一种 scheme，都没有是 `None`；`aster_forge_auth` 的 cookie transport 按它决定，所以 TLS 在不可信代理处终止、请求读成 `http` 时，配置为 `https` 的主机仍然发 `Secure` cookie。原来的 `parse_public_site_origins`、`normalize_public_site_origins_config_value` 和逐项忽略非法值的宽松读取 `runtime_public_site_origins_with` 已删除（#512）。`public_site_*` helper 只处理产品无关的 origin 解析、去重、请求 origin 匹配和 URL 拼接；产品侧仍然保留具体 config key、runtime snapshot、日志上下文和错误映射。

URL helper 的 `field` / `label` 参数是 `&'static str`，作为错误里的字段名；失败返回
`UtilsError::InvalidUrl { field, problem: UrlProblem }`，`problem` 说明违反的规则（`Empty`、`NotAbsolute(UrlParseProblem)`（Forge 自己的语法规则枚举，不是 `url` crate 的 `ParseError`）、
`NotHttp`、`HasUserinfo`、`HasQuery`、`HasPath`、`Wildcard` 等），从不包含 URL 本身。

`url_with_credentials(base_url, username, password, field)` 接收不含 userinfo 的绝对 base
URL 和未经 percent-encoding 的原始凭据，并通过 `url::Url::set_username()` /
`set_password()` 注入。它支持 Redis 的 password-only 形式，保留 path、query 和 fragment，
拒绝已有 userinfo、无 host 和 opaque URL。不要用 `format!()` 拼凭据 URL，也不要把返回的
`Url` 写入 `Debug`、tracing、health detail 或错误上下文；这个值已经包含 secret。

## 错误边界

`UtilsError` 遵守 #307 的错误约定：`Display` 是固定文本，只含调用方给的字段名（`&'static str`）和违反的规则，
从不含被拒绝的值（URL 可能带凭据，数字可能是用户输入）。变体：

- `InvalidUrl { field, problem: UrlProblem }`：URL 或 origin 被拒绝。
- `InvalidNumber { field, problem: NumberProblem }`：数值转换越界或丢符号（`Negative`、`OutOfRange { target }`）、
  非有限值、`Duration` 溢出，以及 `calc_total_chunks` 的分片规则。
- `PathOutsideBaseDir`：配置的相对路径解析到数据 base 目录之外。
- `UniqueUuidExhausted { field, attempts }`：`with_unique_uuid` 的候选全部冲突。
- `ReverseDns(ReverseDnsError)`：反向域名标识被拒绝，规则在 source 里。

产品侧应在配置加载、API handler 或 service 边界映射成具体错误。不要把 `UtilsError` 直接作为产品 API error 类型。

### 带凭据的连接 URL：`url::CredentialedUrl`

Forge 连接的每个数据库、缓存和消息代理端点都是同一个类型（#626）：`[database] url`、`[cache] endpoint`、`[config_sync] endpoint`。原来的 `aster_forge_db::DatabaseUrl`、`aster_forge_redis::RedisEndpoint`、`aster_forge_cache::CacheEndpoint`、`aster_forge_config::ConfigSyncEndpoint` 形状完全相同，已合并为这一个，没有别名。

```rust
pub enum CredentialedUrl {
    Url(String),                                   // 完整 URL，凭据已 percent-encode 在里面
    Credentials { base_url: String, username: Option<String>, password: Option<String> },
}
```

```toml
url = "postgres://user:pass@db.internal/app"
url = { base_url = "postgres://db.internal:5432/app", username = "RAW", password = "RAW" }
```

- serde（`serde` feature）：字符串（`Url`）或 inline table（`Credentials`）两种写法，配置文件和 `ASTER__*` 环境变量的写法不变。
  - 反序列化：table 只接受 `base_url`、`username`、`password`，其他键（如拼错的 `pasword`）被拒绝，错误写出这个键，不含任何值；不会退化成“没有匹配的变体”。
  - 序列化：`Credentials` 只写 `base_url`，从不写 username/password；**`Url` 按原样写出字符串，包括其中的 `user:pass@`**（这是运维写的原文，脱敏会让来回一次悄悄丢掉密码）。**类型层无法阻止加载后的配置泄漏凭据：绝不能把已加载的配置段序列化到输出（日志、health detail、API 响应等）**；Forge 的配置写回器只改文件文本，从不序列化配置段。
- `Debug` 只打印变体（`CredentialedUrl::Url(<redacted>)`），没有 `Display`。
- `From<String>` / `From<&str>`（`Url` 变体），`Default` 是空的 `Url`，即“没有配置”。
- `as_url()`：是完整 URL 时返回它（可能带凭据：只交给连接消费方，不要记日志、序列化或返回给客户端）。`is_blank()`：URL 或 base URL 为空或只有空白。
- `resolve(field)`：连接用的 URL，空白先被拒绝，再把原始凭据经 `url_with_credentials` 编码进 base URL；错误是 `UtilsError::InvalidUrl { field, .. }`，`field` 是配置键（如 `"database.url"`），不含 URL 和凭据。结果带凭据，只交给驱动，不要写进日志、错误、health detail、序列化配置或 API 响应。

各消费方只保留自己的规则：db 校验 scheme 和后端是否编译，redis 校验 TLS scheme，cache 和 config 在 `backend = "redis"` 时要求 endpoint 非空。空白 URL 在每个消费方都在启动时被拒绝，错误写出配置键。

### 启动错误的运维视图：`error::OperatorDetail`

`aster_forge_utils::error::OperatorDetail<'_>` 是所有启动错误共用的运维视图：会让服务起不来的错误类型（如 `aster_forge_db_migration::ForgeMigrationsError`、`MigrationLockError`）从 `operator_detail()` 返回它，它的 `Display` 写出整条错误链，并写出每一环在自己的 `Display`、`Debug`、`source()` 里藏起来的原文（失败 SQL 的驱动消息、旧表导入的拒绝原因、配置解析错误）。错误类型用 `OperatorDetail::new(&error).revealing(reveal)` 构造它：`reveal` 对某一环返回被藏起来的内部错误。`Debug` 只显示错误本身（已脱敏）的 `Debug`。

**只给启动时的运维人员看（stderr 或启动日志）。绝不能返回给客户端、HTTP 响应、API 响应体或任何面向用户的地方：里面可能有 SQL、值和密钥。** 不要在各 crate 里再写一份同样的类型。

## 测试要求

- 每个产品接入点覆盖非法输入。
- 数值转换测试要包含负数、超上限和边界值。
- URL/origin 测试要覆盖 loopback HTTP、HTTPS、wildcard。
- 凭据 URL 测试要覆盖保留字符、空 username、password-only、Unicode、控制字符、已有
  userinfo 和无 authority 输入，并验证错误不含原始 password。
- HTTP range 测试要覆盖 bounded/open-ended/suffix、end 截断、空文件、零 suffix、多段请求、
  `u64` 上界和 unsatisfiable offset。
- trusted proxy 测试要覆盖多代理链。
- CSV 测试要覆盖每个公式前缀（含全角和前导空白）、引号、内嵌 CR/LF、不加引号的 `;` 和 Tab、Unicode、单个空字段，并用独立的 RFC 4180 读取器（`csv` crate）读回。
- 读墙钟的 store 要有 `ManualClock` 往回走的测试：已存储时间戳与读数的差为负时不 panic、不回绕、不提前放行。

## 参考项目

- AsterDrive：URL、proxy、upload chunk、token、临时路径和数值转换场景丰富。
- AsterYggdrasil：适合看轻量项目如何直接调用 Forge utils，避免保留无意义 facade。

## state_directory（Unix）

`StateDirectory::open(path)` 创建 `0700` 目录或验证现有目录，拒绝 symlink、非当前 effective UID 所有者及 group/world writable 权限。`open_lock(name)` 通过目录 fd 打开普通单链接文件，不 truncate 或跟随 symlink；`read(name, maximum_bytes)` 同样检查文件身份并限制读取量；`atomic_write(name, bytes)` 使用随机、exclusive、`0600` 临时文件，sync 后通过相同目录 fd rename 并同步目录。名称必须为单个正常路径组件。

该机制供测试协调与 durable adapter state 共用，不拥有路径选择、文件锁协议或 JSON schema。调用方提供的目录父路径必须已存在；不自动放宽或收紧已有权限。Unix 专用 API 不暗示 Windows ACL 已验证。
