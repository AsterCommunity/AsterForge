---
title: "aster_forge_storage_core"
---

> API 参考：[docs.rs/aster_forge_storage_core](https://docs.rs/aster_forge_storage_core)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_storage_core` 提供 **local / S3-style object storage** 使用的窄基础工具：安全 object key 处理和 S3 配置规范化。

这里的 `storage_core` 指对象存储适配器下方的 primitive，不是产品的通用存储业务核心。它不定义存储 driver trait，也不持有 credential、policy、bucket 绑定或业务文件实体。

产品仓库即使存在名为 `storage` 的模块，也不应该因此整体接入这个 crate。只有 local filesystem / S3 adapter 的 key 或连接字段契约与这里完全一致时，才应逐调用点复用对应 helper。

## 适用场景

- 规范化相对 object key。
- 拼接和剥离 key prefix。
- 校验 key 不逃逸存储根。
- 把安全相对 key 映射到 local filesystem object root。
- 规范化 S3 endpoint 与 bucket。
- 统一 COS、MinIO、R2、AWS S3 等接入前的配置解析。

不适合放在这里的内容：

- 文件表、blob 表和 policy 表。
- 存储驱动生命周期。
- credential 加密。
- 远程节点同步。
- 文件上传业务流程。
- Azure Blob、OneDrive、remote node 等产品级多后端统一抽象。
- connector descriptor、capability negotiation、multipart/presigned 工作流。

## Cargo 接入

```toml
[dependencies]
aster_forge_storage_core = { git = "https://github.com/AsterCommunity/AsterForge" }
```

当前没有 feature flag。

## Object key

源码：`src/object_key.rs`（模块私有，条目从 crate 根导出）

主要 API：

- `normalize_relative_key(value)`
- `normalize_object_key(value)`
- `normalize_object_prefix(value)`
- `join_key_prefix(prefix, key)`
- `strip_key_prefix(prefix, key)`

`normalize_relative_key()` 是底层相对路径 normalizer。它会把空值和 root-like 输入表示为 `"."`，并拒绝上级目录逃逸。

local / S3-style adapter 做具体对象操作时优先用更明确的 helper：

- `normalize_object_key()`：用于 get/put/delete/metadata 这类具体对象操作；会拒绝空值和 root-like 输入。
- `normalize_object_prefix()`：用于 list/prefix scope；空值和 root-like 输入会映射成空 prefix。

产品侧应该把 `StorageCoreError::InvalidObjectKey(ObjectKeyProblem)` 映射为配置错误或 bad request，取决于输入来源。`ObjectKeyProblem` 说明原因（`ParentSegment`、`DrivePrefix`、`NamespaceRoot`），`Display` 不含 key 本身（#307）。

接入注意点：

- object key 是存储内部路径，不等于用户可见文件名。
- 用户文件名校验请用 `aster_forge_validation::filename`。
- 不要手写 `format!("{prefix}/{key}")`，prefix 为空、斜杠重复和逃逸检查很容易漏。

## S3 config

源码：`src/s3_config.rs`（模块私有，条目从 crate 根导出）

主要 API：

- `normalize_s3_endpoint_and_bucket(endpoint, bucket)`
- `NormalizedS3Config`
- `S3ConfigError`
- `S3BucketProblem`

这个 helper 处理 S3 服务的基础连接字段：

- endpoint 为空时允许使用 provider 默认端点，但 bucket 仍然必填。
- endpoint 必须是 `http://` 或 `https://`，并且必须包含 host。
- endpoint 会去掉尾部 `/`，并拒绝 query string / fragment。
- bucket 会 trim，空值返回 `S3ConfigError::MissingBucket`；非空 bucket 必须符合 S3 命名规则：3–63 个小写 ASCII 字母、数字、`.`、`-`，以字母或数字开头和结尾，不能有连续两个点。违反时返回 `S3ConfigError::InvalidBucket(S3BucketProblem)`（`TooShort`、`TooLong`、`InvalidCharacter`、`InvalidStartOrEnd`、`AdjacentPeriods`）。合法 bucket 因此不可能包含 `/`、空白或非 ASCII 字符，不会改写它被拼入的请求路径或主机名。
- endpoint 不合法返回 `S3ConfigError::InvalidEndpoint(S3EndpointProblem)`（`HasFragment`、`NotUri`、`MissingScheme`、`NotHttpScheme`、`MissingHost`、`HasQuery`）。`S3ConfigError` 实现 `std::error::Error`，`Display` 不含 endpoint 或 bucket 本身（#307）。

**Endpoint 的 SSRF / 信任边界**：endpoint 可以指向任意地址，包括 loopback、私网和链路本地/元数据地址（`169.254.169.254` 等）。这是运维配置，不是请求输入；内网 MinIO 或私有化部署是合法场景，所以本 crate 有意不拒绝这些地址。但能改写这个配置的人就能让存储流量打到进程可访问的任意地址：承载 endpoint 的配置面（配置文件、环境变量、管理 API）必须可信并经过鉴权。合法配置不需要这些地址时，产品层可以在自己的配置策略里额外限制。

S3 adapter 仍然负责：

- access key / secret key 来源。
- region 默认值。
- path-style / virtual-host style。
- TLS 和代理配置。
- driver 初始化和健康检查。

### Windows 路径边界

所有 object-key/prefix normalizer 都拒绝规范化后以 Windows drive designator 开头的值，包括 `C:/file`、`C:relative` 和隐藏在 `./` 后的盘符。合法对象段中的冒号（如 `folder/a:b`）继续保留，以保持 S3 对象 key 语义。映射到 Windows 文件系统的 adapter 必须拒绝或可逆编码冒号，避免 NTFS alternate data streams 产生数据流别名；文件系统 containment 和符号链接策略也由 adapter 负责。

## 测试要求

- key 正常化和逃逸拒绝。
- prefix join/strip 在空 prefix、有尾斜杠时稳定。
- S3 endpoint + bucket 的 path-style / virtual-host-style 场景。
- bucket 命名的长度（3/63 与两侧越界）、字符集、首尾字符和连续点边界，以及错误不回显 bucket。
- 产品驱动接入时覆盖真实配置样例，例如 MinIO、R2、COS。

## 参考项目

- AsterYggdrasil：只有 local / S3 object storage adapter，适合直接复用本 crate 的 key 与 S3 配置 primitive。
- AsterDrive：拥有跨 local、S3/COS、Azure Blob、OneDrive 和 remote node 的产品级存储业务层，不应把该业务层对应到本 crate；仅可作为复杂调用方的契约与边界测试参考。
