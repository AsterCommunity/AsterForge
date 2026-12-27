---
title: "aster_forge_config"
---

> API 参考：[docs.rs/aster_forge_config](https://docs.rs/aster_forge_config)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

## 配置段校验契约

Forge 提供 `ValidatableConfig` 作为所有配置段的统一契约，`validate()` 是校验一个配置值的唯一入口（#102）。
叶子段手写 `impl ValidatableConfig`；没有段级规则的类型也要显式返回 `Ok(())`。根配置（以及由多个段组成的嵌套结构）使用
`#[derive(aster_forge_config::ValidateConfig)]`：derive 生成的 `validate()` 按声明顺序无条件调用每个字段的
`validate()`，因此字段漏实现 trait 会在编译期失败；所有段通过后，再运行属性
`#[validate_config(cross_section = path::to::rules)]` 指定的跨段规则（`fn(&Self) -> aster_forge_config::Result<()>`）。
不写这个属性就没有跨段规则。嵌套的 derive 结构会自然递归校验。derive 就是这个结构唯一的 `validate()`：
同时手写 `impl ValidatableConfig` 会编译失败（E0119），所以根配置既不会漏掉段校验，也不会把段校验跑两遍。

```rust
#[derive(aster_forge_config::ValidateConfig, serde::Deserialize)]
#[validate_config(cross_section = AppConfig::cross_section)]
struct AppConfig {
    cache: CacheConfig,
    database: aster_forge_db::DatabaseConfigInput,
}

impl AppConfig {
    /// 段之间的规则；所有段都通过后才运行。
    fn cross_section(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}

// 正式加载：
let config: AppConfig = aster_forge_config::load_config(|| toml::from_str(input))?;
// 加载后又改过的值（CLI 覆盖 database.url）、内存里构造的值、测试注入的值：同一个入口。
config.validate()?;
```

`load_config` 在 loader 之后调用的也就是 `config.validate()`。成本与原来的“先段后根”两步完全相同：同样的调用、
不新增分配或 clone，只在启动和配置重载时发生。

loader 的错误必须是类型化错误（`std::error::Error + Send + Sync + 'static`），失败时成为
`ConfigCoreError::Load(LoaderError)`：`Display` 固定为 "loading the configuration failed"，没有 `source()`，
`Debug` 只显示 loader 错误的 Rust 类型。TOML 或 `config` crate 的解析错误会引用出错的那一行（可能含密钥），
所以原文只能经 `error.operator_detail()` 读取：它返回共享的 `aster_forge_utils::error::OperatorDetail`（揭示 `LoaderError` 持有的原错误），其 `Display` 是完整文本（含行、列和原因），
只在启动时打印到 stderr 或启动日志，永远不要返回给客户端、HTTP 响应或 API body。Forge 配置段（`database`、`logging` 等）自身拒绝时返回
`ConfigCoreError::InvalidSection { section, source }`，source 是那个 crate 自己的错误类型，产品可以
`downcast_ref` 取回。

Forge 配置段可以提供基础校验；产品需要给某一段增加规则时使用组合类型手写这一段的
`ValidatableConfig`，先调用 Forge 段校验，再执行产品规则。产品不能替换或跳过 Forge
基础边界。涉及多个段的规则写进根的 `cross_section` 函数，不要在里面再调用各段的 `validate()`（derive 已经调用过）。

其他 Forge crate 的配置类型由本 crate 中以那个 crate 命名的 feature 实现这个 trait，规则仍只写在那个 crate 里：
产品的 `[database]` 段是 `aster_forge_db::DatabaseConfigInput`，需要 `db` feature，加载时校验调用
`DatabaseConfigInput::validate()`（给出的 URL 非空、凭据能与 base URL 合并、`pool_size` 至少为 1；没写 URL 合法）。
启动时 `resolve(产品默认 URL)` 补上 URL 并整体校验，得到连接用的 `DatabaseConfig`。校验放在输入一侧，因为根配置里存的、
`load_config` 看到的是它；解析后的 `DatabaseConfig` 只在 `resolve` 之后才存在，而 `resolve` 本身就会校验。产品删除自己的
`DatabaseConfig` 副本和转换函数（见 [aster_forge_db](/crates/aster_forge_db/#作为产品配置段)）。忘开 feature 时 derive
编译失败，错误的 note 会指出要开 `aster_forge_config/db`：

```text
error[E0277]: `DatabaseConfigInput` is not a validated configuration section
  = note: a Forge config type is validated through the matching `aster_forge_config` feature:
          `aster_forge_db::DatabaseConfigInput` needs `aster_forge_config/db`
```

产品的 `[logging]` 段不需要 feature：config 本身就通过 `aster_forge_logging` 记日志，所以
`aster_forge_logging::LoggingConfig` 在每个构建里都实现了 `ValidatableConfig`（#295 L2 删掉了原来的 `logging` feature），加载时调用
`LoggingConfig::validate()`（至少一个输出、输出的 feature 已编译、不重复、文件路径以文件名结尾、`retention` 只配合滚动、
`targets` 的键是模块路径），见 [aster_forge_logging](/crates/aster_forge_logging/#配置)。

`aster_forge_config` 提供 Aster 服务的运行时配置公共内核。它负责配置定义注册、结构化值转换、存储字符串验证、默认值 seed 记录生成、定义元数据覆盖、展示脱敏、审计字符串转换、运行时快照 reload diff，以及可选的 Redis reload pub/sub 通知。

它不负责管理 API、前端配置页、翻译文案、产品设置类型的具体规则，也不负责把配置变更写入审计。系统配置表 `aster_forge_system_config` 也归这个 crate（feature `store` / `migrations`，见[系统配置表](#系统配置表)）；产品仓库只需要把自己的配置项注册进 Forge registry，并在产品边界绑定 registry、权限和审计语义。

## 适用场景

- 产品有一组系统配置项，想用统一 registry 驱动默认值、验证、schema 和服务端 metadata。
- 配置值以字符串存储，但 API 需要支持 string array / enum set 这类结构化输入。
- 多个配置项之间存在依赖校验，例如 CORS `allow_credentials=true` 时不能允许 `*` origin。
- 进程内需要可 reload 的配置快照，并且热更新要尊重 `requires_restart`。
- 多进程部署中需要通过 Redis pub/sub 发送“配置已变更，请重新从数据库加载”的通知。

不适合放在这里的内容：

- 产品自己的配置 key 常量。
- 产品自己的 category 列表。
- 产品自己的 i18n key。
- 产品自己的业务实体、产品专属 migration / repository SQL。
- 产品自己的审计详情、权限判断和管理 API envelope。
- 由配置派生出的产品运行时状态，例如邮件模板、审计 action set、Yggdrasil 策略对象。

## Cargo feature

```toml
[dependencies]
aster_forge_config = { git = "https://github.com/AsterCommunity/AsterForge" }
```

可选 feature：

- `openapi`：在 debug + openapi 构建下为公共 API 类型派生 `utoipa::ToSchema`。
- `db`：为 `aster_forge_db::DatabaseConfigInput` 实现 `ValidatableConfig`，产品根配置直接嵌入它作为 `[database]` 段（#197，见[配置段校验契约](#配置段校验契约)）。不选数据库 TLS 后端。
- `store`：系统配置表 `aster_forge_system_config` 的 `SystemConfigStore`（`ForgeStore`），只做运行时读写的组件只开它。不选数据库 TLS 后端：产品在 `aster_forge_db` 上选一次。
- `migrations`：在 `store` 之上加这张表的 Forge 迁移集合 `migrations()` 和旧表导入 `legacy`，给运行迁移的组件开。
- `test-support-notification`：仅测试用，只在 `[dev-dependencies]` 里开，不拉 `store` 或 `aster_forge_db/test-support`（不开任何数据库 feature）。提供 `testing::ScriptedConfigNotifier`（`aster_forge_config::testing`，记录成功发布的 `ConfigReloadMessage`、`publish_attempts()` 计数，`fail_next_publishes(n)` / `fail_all_publishes()` 脚本化失败，`subscribe` 固定返回 `ChannelClosed`）、`InMemoryConfigNotifier::published()`（`PublishedReloads`）和 `ConfigSyncRuntime::disabled_for(namespace)`（只收产品 namespace 的测试用 disabled runtime，runtime id 自动生成）。
- `test-support`（隐含 `store`、`aster_forge_db/test-support` 和 `test-support-notification`）：仅测试用，只在 `[dev-dependencies]` 里开。`SystemConfigStore::delete_any(key)` 删除任意一行（包括 system 行），用来模拟产品之外丢失的行；与上面相同的 notifier 测试支持也在这里可用。
- `database-container-tests`：仅测试用，在 PostgreSQL / MySQL 容器上跑表测试，隐含 `test-support`。

原来的 `sea-orm`、`sea-orm-native-tls` 和 `sea-orm-core` feature 已删除（#172 D7）：配置值枚举上的 `DeriveActiveEnum` 现在只在 `store` 内部使用，产品不再需要也不能用 Forge 的配置枚举去定义自己的 SeaORM 实体。
- `redis-pubsub`：启用 `RedisConfigChangeNotifier`，并通过 `aster_forge_events` 复用 Redis transport 和可重连 subscription supervisor；它只用于跨进程 reload 通知，不表示配置值存储在 Redis。它的 Redis TLS 后端由默认 feature `redis-rustls` 选（下一条）。
- `redis-rustls`（默认）：`redis-pubsub` 开启时选 rustls（aws-lc-rs）：它是弱依赖 feature `aster_forge_redis?/rustls-aws-lc-rs`，不开 Redis 就不编译 TLS（#386，[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/) 2026-12-08 修订）。保留默认 feature 的产品不需要 `aster_forge_redis` 依赖就能用 `rediss://`；Cargo 合并 feature 后，cache、events、config 共用 `aster_forge_redis` 上的这一个选择。要 native-tls 或不要 TLS 的产品在用到的这几个 crate 上都写 `default-features = false`，再在 [`aster_forge_redis`](/crates/aster_forge_redis/) 上选；保留默认又选 native-tls 会得到 `aster_forge_redis` 两个后端同开的编译错误。

```toml
aster_forge_config = {
  git = "https://github.com/AsterCommunity/AsterForge",
  features = ["redis-pubsub"]
}
```

默认不启用 Redis。单进程服务和测试可以使用 `InMemoryConfigNotifier`。

- `generated-secrets`：首次启动时用产品的模板创建 `config.toml`（#481），生成缺失的密钥并写回（#145），并让含密钥的文件只对服务用户可见（#479）。下例生成加密主密钥，所以还要启用 `aster_forge_crypto` 的 `master-key`：

```toml
aster_forge_config = { git = "https://github.com/AsterCommunity/AsterForge", features = ["generated-secrets"] }
aster_forge_crypto = { git = "https://github.com/AsterCommunity/AsterForge", features = ["master-key"] }
```

```rust
use aster_forge_config::file::environment::EnvironmentKeys;
use aster_forge_config::file::generated_secrets::{GeneratedSecret, ensure_generated_secrets};

// 函数指针（#613）：生成器不捕获任何东西。
fn generate_key() -> String {
    aster_forge_crypto::MasterKey::generate().expose_secret().to_string()
}
// 与产品用 config-rs `Environment::with_prefix("ASTER").separator("__")` 读取环境变量的方式一致。
let environment = EnvironmentKeys::from_process("ASTER");
// 先跑的 `migrate_config` 返回的说明（见下文），一路传下去，最后交给 `Logging::init`（#613）。
let notes = migrate_config(/* … */)?;
let report = ensure_generated_secrets(
    &config_path,
    &[GeneratedSecret {
        table: &["auth"],
        key: "mfa_secret_key",
        generate: generate_key,
    }],
    // 产品默认配置的文本（含注释，不含上面的密钥），只在文件不存在时使用。
    &default_config_template,
    |key| environment.sets(key),
    notes,
)?;
// into_parts() 是拆开报告的唯一方式（#613）：拿到内容就同时拿到 notes（must_use），漏不掉。
// 从 content 加载配置，再照常应用环境变量覆盖：content 只含文件里的值，不含环境变量的值。
// 这样本次生成的 secret 一定就是已持久化的那个值；被环境变量覆盖的 secret 以环境变量为准，它不写回文件。
// 给运维的说明（迁移的和这一步的）由报告交回，日志装好后由 init 按级别输出。
let (content, notes) = report.into_parts();
let _logging = aster_forge_logging::Logging::from_config(&config.logging).init(notes)?;
```

语义：

- 环境变量覆盖时从不写回（也不生成）。是否覆盖由 `env_sets_key` 按 key 路径回答，规则与下文 `config-migrations` 相同（同一个 `environment::EnvironmentKeys`）。
- 空字符串视为缺失，原地生成替换；已有 key、注释和格式保留：`toml_edit` 修改解析后的文档再整体序列化，常见写法保持原样，但不承诺逐字节一致（例如交错的点分 key 可能被重新归组）。
- 文件不存在时用 `template` 创建：模板原文加上生成的密钥，走下面同一条写入路径，权限 `0600`（Unix）。所有密钥都由环境变量提供时也会创建，文件就是模板本身。路径上缺失的目录一并创建（默认权限，Unix 上 fsync 到父目录）。并发的首次启动只有一个创建文件（`created()` 为真），其余的用同一个文件、同一组密钥。新文件用不覆盖的 rename 放到位（Linux `renameat2(RENAME_NOREPLACE)`、macOS `renamex_np(RENAME_EXCL)`、Windows 不带 `MOVEFILE_REPLACE_EXISTING` 的 `MoveFileExW`），Linux 文件系统以 `EINVAL` 拒绝这个 rename 时（NFS、不支持 `rename2` 的 FUSE）改用硬链接（macOS 不支持时报 `ENOTSUP`，不再尝试硬链接），两种都是原子的，从不覆盖已有的东西：如果在这之间有锁外的程序（部署脚本、旧版本）建了这个文件，保留那个文件，只往里补缺失的密钥，`created()` 为假；同一次调用里第二次遇到这种文件时返回 `Io`（`AlreadyExists`）。用私有掩码挂载的 FAT 走 rename 即可创建（#497，已在 `fmask=0077` 的 Linux vfat 和 macOS msdos 上核实）。两种都不支持时（macOS 上的 exFAT，可能还有部分 FUSE 和 SMB 挂载），首次启动返回 `ConfigFileError::CreateUnsupported` 拒绝启动，提示运维用产品的默认配置自己创建文件，或者把它放到别的文件系统上；不会退回到可能覆盖文件的写法。不持锁的读取方（包括 `migrate_config_read_only`）只会看到没有文件或完整的文件。Forge 自己创建或写入的每个文件（新配置文件、改写用的临时文件、锁文件、迁移备份）在设成 `0600` 之后都会再检查一次：文件系统忽略权限位时（没有私有掩码的 FAT 或 exFAT，例如按默认 umask 挂载的 Linux vfat），在写入任何密钥之前返回 `ConfigFileError::NotPrivate` 拒绝，提示用保持权限私有的挂载选项（FAT 用 `fmask=0077` 或 `umask=0077`），或换一个保留权限的文件系统；以前在这类挂载上改写会写出别人可读的文件，现在同样拒绝。运维已有、Forge 只读取的文件仍按下面的规则只给 WARN。写入前还会尽力删除中断的写入方留下的临时文件（只删 `<file>.tmp-<pid>-<uuid>`）。已存在的文件（包括空文件）从不取模板里的任何内容；悬空符号链接算已存在，返回 `NotARegularFile`。
- 模板必须是合法 TOML，不能给要生成的密钥赋值（可以不写或写空字符串），密钥路径上的表在模板里必须是表，否则返回 `GeneratedSecretsError::Template`（`TemplateError::InvalidToml`、`SetsSecret`、`NotATable`）。这些都是产品的 bug，每次调用都检查（不论文件是否存在），出错时不读、不建、不写任何东西，所以坏模板在每次启动都会暴露，而不只是全新安装。
- 已存在、且含有任一声明密钥（非空，即使被环境变量覆盖）的文件，如果组或其他用户可以访问（Unix），去掉组和其他用户的权限，属主的权限不变（`0644` → `0600`，`0440` → `0400`）。只通过读取内容的那个句柄修改，不再按路径打开；修改前通过句柄重新读取权限，所以读取之后运维改过的权限（例如 `0400`）不会被放宽。改的是文件而不是名字：有硬链接时所有名字都变私有。setuid、setgid、sticky 位保留。不检查 ACL（macOS 或 Linux 的 POSIX ACL）：ACL 条目仍可能让别人访问权限位已私有的文件。只改进程有效用户拥有的文件，root 也不改别人的文件；符号链接按它指向的文件算：自己拥有的会收紧，别人的不动。改不了（只读挂载、属主是别人、文件系统忽略 chmod）时多一条 WARN 启动说明（文件、权限、怎么处理），照常启动：Kubernetes ConfigMap/Secret 挂载常是 `0644` 或 `0440`，运维无法原地修改，应在挂载定义处（如 `defaultMode`）收紧。这是启动 fail-fast 的有意例外。Windows 上不检查也不修改，文件继承目录 ACL，应限制目录。
- 写入是原子且持久的，由同一个函数完成：同目录私有临时文件（Unix 上通过句柄显式设为 `0600`，不受 umask 影响）写入并 fsync，rename 覆盖，再 fsync 目录（**只在 Unix 上**；Windows 上 std 无法打开目录，只 fsync 文件本身）。旁路 `<file>.lock` 串行化并发启动，后来者在锁内重读并发现 key 已存在，因此并发启动恰好写一次、读到同一个 key。写入方持有锁直到目录 fsync 完成。
- 没有缺失项的启动不取排他锁；但只要锁文件存在（有写入方运行过），它先取共享锁（被写入方占用时等待）、重读、再 fsync 目录（Unix），目录 fsync 成功时，不会用到另一个启动刚 rename 进来、尚未持久的 key，即使那个启动在 rename 与目录 fsync 之间崩溃。在排他锁内发现文件已完整时同样先 fsync 目录。读取方的这次目录 fsync 失败不会让启动失败，照常使用配置，原因作为 WARN 说明放进 `StartupNotes`，不记日志。这时没有上面的保证：如果另一个启动在 rename 后、目录 fsync 前崩溃，这次启动用的 key 可能在下一次崩溃后丢失（只读挂载上不可能有待持久的 rename，所以那里没有这个风险）。
- 锁文件放在解析后的目标文件旁边（`canonicalize`），所以相对路径、绝对路径和符号链接等不同写法共用同一把锁。
- 等锁期间如果文件已被别的启动或运维补全，直接使用补全后的文件，即使它已变成只读或符号链接；只读、链接等写入前提只在本次确实要写时检查。
- 没有缺失项时不改文件内容（权限见上）：不创建锁文件，只读挂载（如 Kubernetes ConfigMap）、符号链接和不可写目录都能正常启动。
- Unix 上写入的文件和锁文件权限恰好为 `0600`，通过句柄显式设置，不受进程 umask 影响（原来是 `0644` 的文件写入后也变为 `0600`；过严的 umask 也不会让下次启动读不了文件）；Windows 上继承目录 ACL，应限制目录。
- 需要写入时：符号链接、存在其他硬链接或非普通文件（如 FIFO，不会阻塞）返回 `NotARegularFile`（rename 会静默断开链接）；只读文件返回 `ReadOnly`；目录不可写返回 `Io`，但配置文件本身也不可写（只读、链接）时报告配置文件的错误，不被目录权限错误掩盖；锁打开失败后重读文件时，change 自己的拒绝错误（例如生成密钥需要的 key 路径不是表）也会原样报告，不被锁错误掩盖；非表路径返回 `NotATable`；非法 TOML 返回只含字节位置的 `InvalidToml`。出错时配置文件不会被替换；旁路 `<file>.lock` 可能已经创建，会保留下来。
- 写入方 rename 成功后目录 fsync 失败时返回 `DirectorySync`（指明目录）：文件已替换，但新生成的 key 能否在崩溃后保留未知，因此不能使用，启动应失败（fail-fast）。重启时 key 已在文件中，按读取路径再次 fsync 目录。
- 不记日志：`ensure_generated_secrets` 在加载配置之前、也就是日志初始化之前运行，日志事件会无处可去。给运维的说明放进调用方的 `aster_forge_logging::StartupNotes`（只有 key 和文件，从不含值）：INFO 是创建了文件（`created <file> with the default configuration`）、每个生成的 key（`generated auth.mfa_secret_key and saved it in <file>`）、收紧了权限；WARN 是权限改不了、使用前目录 fsync 失败。`Logging::init` 必须接收这个收集器，装好 subscriber 后按级别输出，所以调用方忘不掉；没到达日志的说明在收集器 drop 时打印到 stderr。返回的 `GeneratedSecretsReport` 只剩调用方真正要用的：`content()`（要加载的内容）、`created()`、`written()`。
- 错误类型是 `GeneratedSecretsError`：`Template(TemplateError)`，以及 `File(ConfigFileError)`。上面的写入规则属于 `file::write` 模块的唯一写入路径，`config-migrations` 也走同一条路径。

- `config-migrations`：启动时把运维的 `config.toml` 迁移到改名、改形或删除后的 key，而不是拒绝启动、让每个实例手工改文件（#415）。产品按顺序声明迁移，在加载和校验配置之前、`ensure_generated_secrets` 之前调用 `migrate_config`（这样改名的密钥是被搬走，而不是重新生成）：

```toml
aster_forge_config = { git = "https://github.com/AsterCommunity/AsterForge", features = ["config-migrations", "generated-secrets"] }
```

```rust
use aster_forge_config::file::migrations::{
    ConfigMigration, ConfigMigrations, LEGACY_LOGGING_OUTPUTS, migrate_config,
};
use aster_forge_config::file::environment::EnvironmentKeys;

// TODO(1.0): config.toml keys of releases before the Forge adoption; remove when every supported
// upgrade starts from a release that writes the new keys (#399).
const MIGRATIONS: &[ConfigMigration] = &[
    ConfigMigration::Rename { from: &["auth", "mfa_secret_key"], to: &["auth", "master_key"] },
    LEGACY_LOGGING_OUTPUTS,
    ConfigMigration::Remove {
        key: &["config_sync", "topic"],
        reason: "the reload channel is derived from the namespace",
    },
];

// 与产品用 config-rs `Environment::with_prefix("ASTER").separator("__")` 读取环境变量的方式一致。
let environment = EnvironmentKeys::from_process("ASTER");
// 返回给运维的说明：交给接着运行的 ensure_generated_secrets，或者直接交给 `Logging::init`（#613）。
let notes = migrate_config(
    &config_path,
    &ConfigMigrations { env_prefix: "ASTER", migrations: MIGRATIONS },
    |key| environment.sets(key),
    &aster_forge_utils::time::SystemClock,
)?;
```

语义：

- 声明都是 `'static` 的（产品的 `const` 列表）：`ConfigMigration`、`SectionTransform`、`TransformRefusal` 只持有 `&'static` 数据，所以拒绝错误用类型化字段（`ConfigKeyPath`、`EnvironmentFix`、`&'static str`）指明 key，不复制文本。
- 三种原语：`Rename`（连同上方注释把值搬到新 key，必要时创建新表；新旧 key 同时存在时拒绝启动，`Conflict`）、`Remove`（删除，启动说明里给出原因）、`Transform`（`SectionTransform`：表里出现任一旧 key 时，把这张表交给产品函数改写；函数必须移除它声明的所有旧 key，不能承接的值用 `TransformRefusal` 指明 key 拒绝，`Refused`）。
- 按声明顺序执行，每条作用于前面各条的结果；只在匹配时生效，已是新形状的文件只读不写，所以每次启动都可以调用。没有可迁移的内容时不取锁、不建锁文件、不备份，只读挂载照常启动。
- 有迁移生效时，先把原内容写到同目录 `<file>.bak-<UTC 时间戳>`（`0600`，fsync，不覆盖已有文件；同一秒已有同名备份时用 `-1`、`-2`… 后缀），再按 `file::write` 的写入路径原子替换配置文件。只读、链接或非普通文件需要迁移时拒绝（`ConfigMigrationError::File`），文件不变。
- 不记日志：`migrate_config` 在加载配置之前、也就是日志初始化之前运行，给运维的说明作为返回值 `StartupNotes` 交回（#613，没有 `&mut StartupNotes` 参数，产品也造不出空的收集器，只能把加载步骤返回的说明传下去）：INFO 是每条生效的迁移（`migrated <file>: renamed auth.mfa_secret_key to auth.master_key`，key 路径和原因，从不含值）和备份（`saved the previous <file> as <backup>`），WARN 是读取路径上目录 fsync 失败。
- 不能写文件的加载（例如只读的 CLI 检查）用 `migrate_config_read_only(path, plan, env_sets_key) -> Result<ReadOnlyConfig, _>`：读文件，按同样规则在内存里迁移，`ReadOnlyConfig { content, notes }` 交回内容和下次启动会生效的迁移（逐条 INFO 说明），不备份、不写文件、不取锁；文件不存在返回 `None`，是否算错误由产品决定；目录等非普通文件是 `ConfigFileError::NotARegularFile`，读失败是 `Io`。产品不再自己读文件、自己处理 `NotFound`。

```rust
let ReadOnlyConfig { content, notes } =
    migrate_config_read_only(&config_path, &plan, |key| environment.sets(key))?;
// 启动日志的命令把 notes 交给 `Logging::init`；自己输出的命令用 `notes.take()`。
match content {
    Some(content) => builder = builder.add_source(File::from_str(&content, FileFormat::Toml)),
    None if allow_missing => {}
    None => return Err(missing_configuration(&config_path)),
}
```
- 环境变量从不改写：环境变量设置了旧 key 时拒绝启动（`Environment`），错误里给出旧 key、它的规范变量名（`<env_prefix>__<表>__<KEY>`，大写）、新变量名、替代配置或删除原因。是否设置由产品回答：`env_sets_key` 收到 key 路径（`&["auth", "mfa_secret_key"]`），而不是 Forge 拼出的变量名。用 config-rs `Environment::with_prefix(prefix).separator("__")` 读环境变量的产品传 `environment::EnvironmentKeys::from_process(prefix)` 的 `sets`（`generated-secrets` 用同一个）：它按 config-rs 0.15 的规则匹配（整个变量名不区分大小写，`<prefix>__` 前缀，其余部分的 `__` 与 `.` 等价，空值也算设置，非 Unicode 变量名跳过），所以 `ASTER__AUTH.MFA_SECRET_KEY`、`aster__auth__mfa_secret_key` 都算设置了 `auth.mfa_secret_key`；设置表下的 key（`ASTER__OLD__X`）或数组元素（`ASTER__OLD[0]`）也算设置了 `old`；config-rs 的路径解析器解析不了的 key（含非 ASCII 字母、空段）按它的做法当作一个顶层字面 key。不读环境变量的加载传 `|_| false`。
- 同一个 key 被多个环境变量设置时，config-rs 按 `HashMap` 的迭代顺序依次写入，生效的值实际上是随机的；对密钥来说就是随机的有效密钥。`EnvironmentKeys::collisions()` 列出这样的冲突（#432）：两个变量设置同一个 key（`ASTER__AUTH__JWT_SECRET` 与 `aster__auth.jwt_secret`），或一个设置 key、另一个设置它下面的 key 或数组元素（`ASTER__OLD` 与 `ASTER__OLD__X`、`ASTER__OLD[0]`），按最外层 key 归为一组报告。负下标从数组末尾数，名字里看不出数组长度，所以它可能是任何元素：`ASTER__OLD[-1]` 与 `ASTER__OLD[0]`、`ASTER__OLD[1]` 都冲突（`[0]` 与 `[1]`、`[-1]` 与 `[-2]` 不冲突），经它连起来的变量算一组。key 按与 `sets` 相同的路径规则比较，解析不了的字面 key 只与同一个字面 key 冲突。产品在加载配置前检查，非空就拒绝启动（fail-fast），用 `Display` 指明变量名和 key（从不读值）：

```rust
let environment = EnvironmentKeys::from_process("ASTER");
if let Some(collision) = environment.collisions().next() {
    // "the environment variables ASTER__AUTH__JWT_SECRET and aster__auth.jwt_secret collide on
    // auth.jwt_secret; keep one"
    return Err(AppError::config(collision.to_string()));
}
```
- `LEGACY_LOGGING_OUTPUTS` 是 Forge 声明的迁移：把 AsterDrive / AsterYggdrasil 接入 `aster_forge_logging` 之前的 `[logging]` 键 `format`、`file`、`enable_rotation`、`max_backups` 换成一个 `[[logging.outputs]]`（空 `file` 为 console 输出，非空为 file 输出；`enable_rotation` 对应 `rotation = "daily"` / `"never"`，`max_backups` 对应轮转时的 `retention`）。同时出现 `outputs`、类型不对、`format` 不是 `text`/`json`、`max_backups = 0` 时拒绝，要求手工修改。
- 迁移机制本身是常规功能；每条具体声明（产品的，以及 Forge 自己的 `LEGACY_LOGGING_OUTPUTS`）都是兼容旧配置的路径，标注 `TODO(1.0): ...; remove when ... (#399)`。
- 内联表（`auth = { ... }`）与标准表一样读取和追加；缺失的表按标准表创建。
- 启动说明只含 key 名、原因和路径，不含值；错误不含值和文件内容。
- 阻塞等待锁，只在启动阶段调用。

已知限制：

- **Windows 不检测硬链接**：std 在 Windows 上的链接数 API 尚未稳定，Forge 不为此写 unsafe FFI。在 Windows 上写入有其他硬链接的配置时只替换这个文件名，其他链接仍是旧内容。该行为写在 `cfg(windows)` 测试里，但 CI 只在 Linux 上跑本 crate，未实际执行。
- **空值会被重新生成**：如果产品的已有数据可能是用空 key 加密的（Drive 的 MFA wrapper 以前接受空 key），产品必须在调用前拒绝这种配置，否则重新生成的 key 打不开旧数据。

产品保留字段名、环境变量名、哪些 secret 需要生成以及旧明文值的升级。生成的 key 再交给 `aster_forge_crypto::MasterKey::new` 校验（见 `aster_forge_crypto`）。

## 模块地图

两个领域：`config.toml` 文件领域在公开模块 `aster_forge_config::file` 下（`write` 唯一写入路径、`migrations` 键迁移、`generated_secrets` 生成密钥、`environment` 环境变量键）；数据库里的运行时系统配置都从 crate 根导出。

主要 API 分组：

- `ConfigKey<T, R>`：一个运行时设置的唯一声明：key、类型 `T`、默认值（#512），`R` 是声明它的 registry 的标记类型（#613）。读取（`read`）只认同一个 `R` 的缓存和快照，见[设置声明](#设置声明-configkey)。
- `SettingValue`：设置能持有的类型：`FromStr`（错误不含输入）、`Display`（存储形式）和 `VALUE_TYPE`。Forge 为 `Bounded<B>`、`FiniteF32`、`Switch`、`bool`、`String`、`MultilineText`、`StringList` 实现了它。
- `ConfigDefinition`：一个系统配置项的注册定义（元数据），由 `define_config_group!` 里的声明构造；声明时的 builder 方法在 `ConfigDeclaration<R>` 上（它还带着读同一个 registry 的跨字段校验）。
- `ConfigGroup<R>`：registry 列出了这个 group：`define_config_registry!` 为它列出的每个 group 实现，group 里的每个 key 都要求它，所以忘了列出的 group 编译不过。
- `ConfigRegistry<R>`：配置定义注册表，`R` 是宏声明的标记类型，持有它列出的所有 group 的定义，负责 key 查找、结构验证、按设置类型检查写入值、API value 到 storage value 的预处理、default seed 记录生成和 metadata overlay。
- `ConfigValue`：API-facing 配置值，当前支持 scalar string 和 string array，并提供存储转换、展示脱敏和读取容错。
- `ConfigValueType`：存储值类型，包括 `string`、`multiline`、`string_array`、`string_enum`、`string_enum_set`、`number`、`boolean`。`number` 的结构校验要求有限数值——`NaN`/`inf`/`-inf` 字面量虽然能被 f64 解析，但会被拒绝，防止非有限值传播进读取方的算术。
- `parse_single_string_enum_selection()`：给产品单选类型的 `FromStr` 用，解析 `string_enum` 存量普通字符串（先 trim），数组等其它形态按未知值拒绝。
- `parse_string_enum_set_selection()`：给产品枚举集合类型的 `FromStr` 用，解析 `string_enum_set`，按权威顺序返回。
- `StringList`：JSON string array 设置；产品在它之上做 URL、域名、枚举等业务规范化。
- `ConfigSource`：`system` / `custom` 来源。
- `ConfigVisibility`：`private` / `public` / `authenticated` 可见性。
- `SystemConfigEntry::present()`：API 展示一行配置（脱敏、lossy 读取），唯一的展示入口（#613）。
- `config_value_audit_string(value_type, value, sensitivity: ConfigSensitivity, on_invalid)`：审计详情用脱敏和 lossy 字符串 helper；按行脱敏时传 `SystemConfigEntry::sensitivity()`。
- `SystemConfigEntry`：一条系统配置记录，`SystemConfigStore` 读写的、runtime 快照缓存的、管理 API 展示（`present()`）的都是它；测试 fixture 直接构造。
- `SystemConfigStore`（feature `store`）：`aster_forge_system_config` 表的唯一入口，见[系统配置表](#系统配置表)。
- `SyncRuntimeConfig<R>` / `SyncConfigSnapshot<R>`：基于标准库 `RwLock` 的同步热读配置缓存，唯一的 runtime cache（#613）；`R` 是它所存 registry 的标记类型，产品用一个别名 `type RuntimeConfig = SyncRuntimeConfig<Product>;`。
- `ConfigKey::read` / `ConfigReadError`：按类型读取运行时配置（#478、#512），见[类型化的运行时设置](#类型化的运行时设置)。
- `ConfigChangeNotifier`：reload 通知抽象。
- `ConfigReloadMessage`：跨进程 reload 信号载荷。

## Registry 边界

产品侧应该用 registry 作为唯一的系统配置定义来源。不要再维护一份独立的 `match key { ... }` 分发表，也不要让默认 seed、schema API、更新验证分别读取不同的定义列表。

每个设置只声明一次：一个 `ConfigKey<T>` 常量，给出 key、类型和默认值。注册定义、写入检查和读取都从这个常量来，所以三者不会不一致，也不存在没有写入检查的定义（#512）。

## 设置声明 `ConfigKey`

```rust
use aster_forge_config::system::{ConfigKey, ConfigVisibility};
use aster_forge_utils::setting::{Bounded, Bounds, CountBounds};

/// 回收站保留天数：1 到 3650。
pub enum RetentionDays {}
impl Bounds for RetentionDays {
    const MIN: u64 = 1;
    const MAX: u64 = 3650;
    const NAME: &'static str = "retention (days)";
}
impl CountBounds for RetentionDays {}

// src/config/definitions/mod.rs：registry 只声明标记类型并列出各领域的 group。
aster_forge_config::define_config_registry! {
    pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [site::Site, storage::Storage];
}

// src/config/definitions/site.rs：每个领域模块声明自己的设置。
use super::Product;

aster_forge_config::define_config_group! {
    pub group Site: ConfigGroup<Product>;

    pub const SITE_NAME: String = ("site_name", || "Aster".to_owned())
        .i18n("settings_site_name_label", "settings_site_name_desc")
        .in_category("site.branding")
        .described("Application name shown in public UI contexts")
        .visible_to(ConfigVisibility::Public);
}

// src/config/definitions/storage.rs
use super::Product;

aster_forge_config::define_config_group! {
    pub group Storage: ConfigGroup<Product>;

    pub const TRASH_RETENTION_DAYS: Bounded<RetentionDays> =
        ("trash_retention_days", Bounded::new::<7>)
            .in_category("storage")
            .described("Days before deleted items are purged");
}
```

registry 横跨多个模块：`pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [site::Site, storage::Storage];` 声明 registry 和它的标记类型 `Product`，并列出各领域模块的 group；每个领域模块用 `define_config_group!` 声明自己的设置，`ConfigGroup<Product>` 用导入的路径（或 `crate::` 路径）写出它属于哪个 registry。registry 按列出的顺序、每个 group 内按声明顺序持有所有定义（`definitions()`、默认值 seed 都按这个顺序），并在编译期检查所有 group 的 key 合起来不重复、不为空。小 registry 也一样写：一个 registry 加一个声明在旁边的 group，没有第二种写法。

group 的头写成 `可见性 group 名字: ConfigGroup<Product>;`：宏声明一个同名的单元结构体（名字用 CamelCase），registry 按路径列出它。每个设置写成 `可见性 const 名字: 类型 = (key, 默认值) .builder(...)…;`，宏在声明模块里按写出的可见性声明 `pub const SITE_NAME: ConfigKey<String, Product>`，并把它的定义放进 group。key 的类型、默认值、builder 参数都在声明模块里解析，`super::`、`self::` 照常用。registry 的标记类型和 registry 本身也直接声明在声明 registry 的模块里，列出的路径照常解析。registry 和它的 group 要在同一个 crate，标记类型的可见性不低于 key。

**key 绑定在自己的 registry 上（#613）**：`ConfigKey<T, R>::read` 只接收 `ConfigValueLookup<R>`，也就是同一个 registry 的缓存 `SyncRuntimeConfig<R>`、快照 `SyncConfigSnapshot<R>`，或者 `REGISTRY.lookup(...)` 包起来的测试数据。另一个 registry 用同一个存储 key、换一个类型声明的 key（`SHADOW: String = ("smtp_security", ..)`）读不了这个 registry 的缓存，编译不过（`compile_fail,E0277` doctest）。

**宏挡住的是失误，不是故意绕过（47，2026-12-11）**：编译期拒绝的有：别的 registry 的 key（上面）；一个 group 内或跨 group 的重复 key、空 key 和只有空白的 key（`E0080`）；registry 没列出的 group（`ConfigGroup<R>` 没实现，`E0277`；不拦的话它的 key 永远只读到默认值）；一个 group 被另一个 registry 列出（group 头里写的是哪个 registry 就只属于它，`E0308`）；key 按它声明的可见性可见，私有 key 在别处够不着（`E0603`）。`ConfigKey::new` 是 crate 私有，key 只能经 `define_config_group!` 声明。产品自己的代码故意调用 `#[doc(hidden)]` 的 `__` 函数或手写 `ConfigGroup` impl 不在威胁模型里，宏不防。

要写出标记类型的只有两处，这是绑定本身决定的：跨字段校验（`fn(&dyn ConfigValueLookup<Product>, ..)`）和接收 key 的辅助函数（`fn f<T>(key: &ConfigKey<T, Product>)`）。store（`SystemConfigStore`）、同步 runtime（`ConfigSyncRuntime`、`ConfigCheck`）和 `DerivedConfig<D>` 都不带它；缓存和快照各用一个别名。

剩下的缺口（如实写明）：故意为影子 registry 另建一个 store、从同一张表加载一份 `SyncRuntimeConfig<Shadow>`，能读出原始值：存储的行不带类型。编译器保证的是“一个 key 读不了别的 registry 的缓存”，不是“表只有一种读法”。

- key、值类型（`T::VALUE_TYPE`）、默认值（`T` 的 `Display`）和写入检查（解析成 `T`，存它的 `Display`）都来自 `ConfigKey`，`ConfigDefinition` 的字段是私有的，产品改不了它们。其余元数据用 builder 方法设置：`i18n(label, description)`（前端 i18n key）、`in_category`、`described`、`restart_required`、`sensitive`、`visible_to`、`validated_with`。没设置的默认是 private、系统所有、不需要重启、不敏感。
- 有自己规则的设置（origin 列表、枚举选择、长度上限）是产品自己的类型：实现 `FromStr`（错误的 `Display` 不能包含输入）、`Display`（存储形式，`FromStr` 要能读回）和 `SettingValue`（`VALUE_TYPE`）。原来挂在定义上的 `normalize_fn` 和 `ConfigNormalizer` 已删除（#512）：同一个设置不能再有两份规则。

```rust
use std::str::FromStr;
use aster_forge_config::system::{ConfigKey, ConfigValueType, SettingValue};

/// 站点名：去掉首尾空白，最多 80 个字符。
pub struct SiteName(String);

#[derive(Debug, thiserror::Error)]
#[error("site name must be at most 80 characters")]
pub struct SiteNameTooLong;

impl FromStr for SiteName {
    type Err = SiteNameTooLong;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        if value.chars().count() > 80 {
            return Err(SiteNameTooLong);
        }
        Ok(Self(value.to_owned()))
    }
}

impl std::fmt::Display for SiteName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl SettingValue for SiteName {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

aster_forge_config::define_config_registry! {
    pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [Site];
}
aster_forge_config::define_config_group! {
    pub group Site: ConfigGroup<Product>;
    pub const SITE_NAME: SiteName = ("site_name", || SiteName("Aster".to_owned()));
}
```

产品类型的 `Display` 必须能被自己的 `FromStr` 读回同一个值，否则保存下来的值下次启动就读不了。每个产品类型在测试里调用一次 `aster_forge_config::testing::assert_setting_round_trips(&SITE_NAME, &["  Aster  ", ""])`（feature `test-support`，只放 `[dev-dependencies]`）：每个样例都能解析，它的 `Display` 符合类型的 `VALUE_TYPE`（boolean 只能是 `true`/`false`，string array 必须是 JSON 字符串数组），并解析回相等的值、再打印出同样的文本，`ConfigKey` 的默认值也一样。样例里放上类型会规范化的输入（首尾空白、别的写法）。

registry 只能用 `define_config_registry!` 构造（#522，没有公开的 `ConfigRegistry::new`）：宏在编译期拒绝它所有 group 里重复的（同一 group 内或跨 group）、空的或只有空白的 key，并给 registry 一个 `RegistryId`：标记类型的 `TypeId`。每个 registry 声明自己的标记类型，所以两个 registry 不会同一个 id（哪怕包着同一份定义）；`RegistryId` 不能从字符串构造，也读不出内容。原来的定义列表（`static REGISTRY = [A.definition(), ..];`）和定义切片（`pub static CONFIG_REGISTRY = ALL_CONFIGS;`）两种写法已删除（#613），把设置直接写在 `define_config_registry!` 里的写法也已删除：设置只在 `define_config_group!` 里声明。`default_seed_records()` 入口仍做一次运行时校验。

需要当前快照中其他 key 的约束放 `validated_with(dependency_validator)`：它在写入检查之后运行，收到规范化后的值和调用方提供的 `lookup`，拒绝时用 `ConfigCoreError::rejected_value(key, error)` 返回产品自己的错误。可以跨 group 读取同一 registry 的设置。生成默认值时，前面的设置读到已规范化的值，后面的设置由 `ConfigKey::read` 返回声明的默认值；默认值应稳定且能按存储类型往返。

内置默认值用常量构造，编译期检查：`FiniteF32::constant(11.5)`、`DisplayText::from_static("Aster")`、`PublicAssetUrl::from_static("/favicon.svg")`、`MailFromName::from_static(..)`、`MailTemplateSubject::from_static(..)`、`MailTemplateBody::from_static(..)`。写在 `const` 项（或 `const { }` 块）里，不合规则的值编译不过，不需要运行时解析和 `expect`。它们只接受 `FromStr` 原样存下的值（已去首尾空白等），在运行时调用时不合规则会 panic（消息写明是哪个构造函数、哪条规则），所以运行时得到的文本用 `parse`。注意：只有在常量里求值才在编译期检查。写在 `const fn` 里的调用（比如 `const fn bundled_subject(self)` 的 `match self` 分支里返回 `from_static(..)`），这个函数在运行时被调用时就在运行时求值，不合规则会在启动时 panic，所以每个这样的调用都包一层 `const { }`（或者每个值写成一个 `const` 项）。

### 结构校验与完整校验

写入检查有三个入口（#613），都走同一条完整校验链：

- `normalize_value(lookup, key, value)`：已注册 key 的存储字符串（以密封形式存的设置传信封），返回 `CheckedValue`。
- `storage_value(lookup, key, value)`：任何 key 的存储字符串，管理端按存储形式保存、导入、CLI 用它：已注册 key 走 `normalize_value`，其他 key 走 `custom_value`，返回 `StorageValue`。两个产品原来各自写的 `contains_key ? normalize_value : custom_value` helper 就是它，删掉换成它。
- `value_to_storage_for_key(lookup, key, &ConfigValue)`：请求里的 API 值，先按注册类型转换再检查，返回 `StorageValue`；以密封形式存的设置直接拒绝。

原来只做结构检查的 `validate_value_structure` 和只收已注册 key 的 `value_to_normalized_storage` 已删除（#613）：前者连文档都说不能单独使用，后者是 `value_to_storage_for_key` 的子集。只要结构检查（不解析设置类型、不执行 dependency validator）时用 `validate_storage_value(value_type, value)`。

`normalize_value(lookup, key, value)` 是完整校验，按顺序执行：查找定义、输入结构校验、解析成设置类型并存它的 `Display`（拒绝时是 `ConfigCoreError::InvalidTypedValue`）、输出结构校验、dependency validator。boolean 类型的定义先去掉首尾空白再解析。任一步失败就立即返回，后续阶段不执行。dependency validator 接收规范化后的值，`lookup` 由调用方提供，不会自动包含此次更新；validator 用 `ConfigKey::read(lookup)` 读其他设置。

**写入只收 registry 造的值**（#522）：`normalize_value` 返回 `CheckedValue`（造它的 registry 的 `RegistryId`、定义的序号、key 和存储文本，字段私有，只有 registry 能造），`custom_value(key, value)` 返回 `CustomValue`（registry 拒绝已注册的 key，返回 `ConfigCoreError::RegisteredKeyAsCustom`），`storage_value` 和 `value_to_storage_for_key` 返回二者之一 `StorageValue::{Registered, Custom}`。`upsert` / `upsert_in` 只收 `StorageValue`（`SystemConfigUpsert.value` 持有它，测试 helper 可以直接返回一个 upsert）。`ensure_system_value_if_missing` / `ensure_system_value_if_missing_in` 和 `rewrite_value_in` 的闭包给的是存储字符串，但由 store 用自己的 registry 在事务里检查（#613），拒绝时返回 `SystemConfigStoreError::RefusedValue`，什么都不写。请求值的大小限制与 registry 默认值的错误分类见下文“值的上限”。

- **秘密**：以密封形式存的设置用 `SealedSecret` 类型（`SettingValue::SEALED`）：要么未设置（空文本），要么是格式正确的 secret envelope（`aster_forge_crypto::SecretEnvelope`），明文会被写入检查拒绝（`InvalidTypedValue`）。这样的定义自动是 sensitive，请求路径（`value_to_storage_for_key`）直接拒绝它（`ConfigCoreError::SealedSetting`）。产品先按自己的规则检查明文、密封（`SecretSealer::seal`），再把信封交给 `normalize_value`。
- **lookup**：请求路径上的 `normalize_value` 只是基于调用方快照的预检。带依赖校验器的 `upsert` / `upsert_in` 先取共享依赖锁，再锁定或插入目标行，按写事务中的值重验目标键。`ensure_system_value_if_missing` / `ensure_system_value_if_missing_in` 和 `rewrite_value_in` 也在事务里检查候选值，只有带依赖校验器的键才为此读取已存行。先修复被依赖的旧格式，再修依赖它的设置。

**跨键保证的范围**：所有写入方必须使用同一 registry，并在每一个可能破坏组合的键上声明对应规则。例如 A 与 B 不能同时开启，A 和 B 都要校验对方。store 只运行目标键的校验器，不会反向查找依赖它的键。没有校验器的普通键不参与串行化；未注册的 custom 键没有可供校验器读取的 `ConfigKey`，它的 upsert 和删除都只锁目标行。单独加锁不能验证删除后的组合。

校验和转换不执行数据库写入、审计、快照更新或通知。以密封形式存的配置由产品先检查明文、密封，再把信封交给 `normalize_value` 检查；不要把明文交给只接受信封的设置类型。跨字段规则通过同一 registry 的类型化设置读取信封，明文规则由产品负责。

## 默认值 seed

`ConfigRegistry::default_seed_records()` 按声明顺序检查全默认组合（结构、类型和依赖）；默认值本身有误时，`SystemConfigStore::ensure_defaults()` 在事务前返回 `InvalidRegistry`。

`ensure_defaults()` 在同一事务中删除废弃键、补入缺失的默认值、修复存量行的元数据，返回 `SeedReport { inserted, deprecated_deleted }`。只要 registry 含依赖校验器，就在删除或补种前取共享依赖锁。若有存量值不同于默认值，循环结束后只复核**本次新插入且带校验器**的默认值。复用已锁定的行，不额外查表，也能看到声明在后面的存量设置。

例如默认允许某项功能，但存量配置已关闭它所需的服务，补入这个功能开关时就会返回 `RefusedValue`，本批插入、元数据修复和废弃键删除全部回滚。只修元数据不会改写或重新校验存量值；旧数据迁移和启动时的组合检查仍由产品负责。

## 更新流水线

推荐的系统配置更新顺序：

1. 产品检查权限、key 是否允许直接更新，以及 system key 是否禁止修改 visibility。
2. 按设置分两支得到 `StorageValue`：
   - 普通设置和 custom key：用 `ConfigRegistry::value_to_storage_for_key()` 转换 API 值并完成已注册 key 的完整校验；custom key 的领域规则由产品补充。
   - 以密封形式存的秘密：产品先按自己的规则检查明文、密封，再用 `normalize_value` 检查信封，得到它的 `CheckedValue`。明文不进只接受信封的设置类型。
3. `is_sensitive` 仅控制脱敏，不会自动加密：密封由第 2 步的产品分支负责。
4. 在同一个数据库事务中调用 `SystemConfigStore::upsert_in()` 写入这个值，并记录产品审计；秘密审计值使用脱敏 helper。
5. 提交事务。任何校验、密封、写入、审计或提交失败都不能提前更新快照或发布通知。
6. 从已提交记录生成本进程 runtime 值，按产品需要解码秘密，再更新 snapshot 和派生状态；尊重 `requires_restart`。
7. 多进程部署时发布仅含 key 的 reload 通知。

custom key 不在 registry 中，通常按产品策略固定为 string 类型，并由产品自己决定 visibility 和权限边界。

产品 service 示例（`authorize_config_write`、`is_sealed_secret`、`seal_config_secret`、`write_config_audit` 和 `decode_runtime_row` 均由产品实现；`ProductError` 在产品边界接收 Forge 错误）：

```rust
authorize_config_write(actor, key, visibility)?;
// The cache is a lookup itself; `snapshot()` is test-support only (#613).
let lookup: &aster_forge_config::system::SyncRuntimeConfig<Product> = &runtime_config;
let value: aster_forge_config::system::StorageValue = if is_sealed_secret(key) {
    // Product rules on the plaintext, then the seal; the registry checks the envelope.
    let envelope = seal_config_secret(key, &value)?;
    CONFIG_REGISTRY.normalize_value(lookup, key, &envelope)?.into()
} else {
    CONFIG_REGISTRY.value_to_storage_for_key(lookup, key, &value)?
};
let saved = aster_forge_db::transaction::with_transaction(
    writer_db,
    async |txn| -> Result<aster_forge_config::system::SystemConfigEntry, ProductError> {
        let saved = system_config_store
            .upsert_in(txn, aster_forge_config::system::SystemConfigUpsert {
                value,
                visibility,
                sensitivity: None,
                updated_by: Some(actor.id),
            })
            .await?;
        // Redact from the saved row, not from the registry: a custom row that is already
        // sensitive stays sensitive under `sensitivity: None`, and so does a sensitive custom
        // row a registry key took over.
        let audit_value = aster_forge_config::system::config_value_audit_string(
            saved.value_type,
            value.as_str().to_owned(),
            saved.sensitivity(),
            |error| aster_forge_logging::warn!(error = &error as &dyn std::error::Error, "invalid config audit value"),
        );
        write_config_audit(txn, actor, &saved, &audit_value).await?;
        Ok(saved)
    },
).await?;
// with_transaction 返回成功时，写入与审计已经提交。
runtime_config.apply(decode_runtime_row(saved.clone())?);
config_sync.publish_reload([saved.key]).await?;
```

值已经校验由类型证明：`upsert_in` / `upsert` 只收 registry 造的 `StorageValue`，把它的文本原样存下；registry 另外提供记录元数据。需要原子写入与审计时用 `upsert_in` 并传入产品事务；`upsert` 在 store 自己的连接上开一个事务，不包含产品审计。

提交后的解码、派生状态更新或通知失败不能撤销数据库提交。产品应区分“写入已提交但传播失败”与“写入失败”，记录并恢复传播，不能把通知失败当成事务回滚。针对会拒绝旧值的编码规则，提交前也应确认编码后的记录可解码。完整可执行边界测试见 [`system_config_table.rs`](https://github.com/AsterCommunity/AsterForge/blob/master/crates/aster_forge_config/tests/system_config_table.rs)（三种数据库）。

API 迁移：原 `ConfigRegistry::validate_value()` 后来改名 `validate_value_structure()`，#613 删除，只要结构检查时用 `validate_storage_value(value_type, value)`。

## 系统配置表

`aster_forge_system_config` 归这个 crate（RFC 0001 第 3 阶段，#172）：entity 是 crate 私有的，产品只通过 `SystemConfigStore` 读写，记录类型是 `SystemConfigEntry`。`aster_forge_system_config_lock` 是它的附属单行锁表（依赖校验器写入的跨事务串行化，同属 config 迁移集合）。

| 列 | 说明 |
| --- | --- |
| `id` | 主键 |
| `key` | 配置 key，唯一，`varchar(128)`，按字节比较（MySQL 上是 `utf8mb4_0900_bin`） |
| `value` | storage string，列表值是 JSON 文本（MySQL 上是 `TEXT`）。三个后端都最多 65 535 字节（`SYSTEM_CONFIG_VALUE_MAX_BYTES`），更长的值在写入前被拒绝（`ValueTooLarge`） |
| `value_type` | `string` / `multiline` / `string_array` / `string_enum` / `string_enum_set` / `number` / `boolean` |
| `requires_restart` | 热更新是否忽略 |
| `is_sensitive` | API 和审计是否脱敏 |
| `source` | `system` / `custom` |
| `visibility` | `private` / `public` / `authenticated` |
| `namespace` | 产品 namespace，现有服务为空 |
| `category`、`description` | 产品的分组和说明 |
| `updated_at`、`updated_by` | 最后一次修改的时间和操作者 |

### 启动

运行迁移的组件开 `migrations`，把 `aster_forge_config::system::migrations()`（领域 `com.astercosm.forge.config`，条目 `com.astercosm.forge.config/m20261204_000001_system_config`、`com.astercosm.forge.config/m20261223_000001_system_config_lock`）extend 进 `ForgeMigrations`；只读写的组件开 `store`，用 `SchemaPreflight::new(&db, clock.clone()).require::<SystemConfigStore>()` 拿到同样的 `ForgeReady`。store 在启动时构造一次，之后 clone（clone 共享连接池）：

```rust
use aster_forge_config::system::{SystemConfigStore, SystemConfigStoreConfig};
use aster_forge_db::schema::ForgeStore;

let forge = aster_forge_db_migration::ForgeMigrations::new()
    .extend(aster_forge_config::system::migrations());
let ready = aster_forge_db_migration::run_product_migrations::<Migrator>(&db, forge, &lock, clock.clone()).await?;
let system_config_store = SystemConfigStore::connect(
    &ready,
    SystemConfigStoreConfig::new(&CONFIG_REGISTRY, DEPRECATED_SYSTEM_CONFIG_KEYS),
)?;
system_config_store.ensure_defaults().await?;
```

没有 extend 这个领域时，`connect` 在启动时失败，错误写明缺哪张表、该 extend 哪个领域；表或列缺失由 `run_product_migrations` 一次报全。`SystemConfigStore` 没有别的构造方式。

### 操作

| 方法 | 连接 | 语义 |
| --- | --- | --- |
| `list_all()` | store 的连接 | 全部行，按 id |
| `list_page(limit, cursor: Option<&IdCursor>)` | store 的连接，一个只读快照 | 按 id 的游标分页（#172 D4，只有游标，没有 offset），`limit` 是 `aster_forge_api::PageLimit`，超过 `SYSTEM_CONFIG_PAGE_MAX_LIMIT`（100）时截到 100，返回 `aster_forge_api::CursorPage<SystemConfigEntry, IdCursor>`（`items`、`total`、夹过的 `limit`、`next_cursor`，最后一页为 `None`）。总数和这一页在同一个快照里读（#728），并发写入要么两边都有，要么都没有；下一页传上一页的 `next_cursor` |
| `find(key)` | store 的连接 | 一行或 `None` |
| `list_all_in(txn)`、`find_in(txn, key)` | 产品事务 | 同 `list_all` / `find`（共用同一个查询），在事务里读，能看到事务自己未提交的写入，不加锁 |
| `list_visible_custom(ConfigAudience)` | store 的连接 | 客户端能看到的 custom 行，按 key：`Public` 只含 `public`，`Authenticated` 再加 `authenticated`（#172 D9，替代 `include_authenticated: bool`） |
| `lock_key_in(txn, key)` | 产品事务 | 锁住这一行直到事务结束，返回加锁后读到的行（#172 D3，见下） |
| `upsert_in(txn, SystemConfigUpsert)` | 产品事务 | 写入 registry 造的一个值（`StorageValue`），返回写入后的行 |
| `upsert(SystemConfigUpsert)` | store 的连接，自带事务 | 同上，不和产品数据一起提交 |
| `delete_custom_in(txn, key)` | 产品事务 | 只删除当前 registry 未声明的 custom 行；已注册的键即使尚未从 custom 接管为 system 也拒绝删除 |
| `rewrite_value_in(txn, key, rewrite)` | 产品事务 | 启动时规范化存量格式：`rewrite` 看锁住的行，返回新的存储字符串才写，store 用自己的 registry 在事务里检查，拒绝是 `RefusedValue`（#613）；返回 `ValueRewrite::{Rewritten, AlreadyStored, Declined, NoRow}`；`updated_at`、`updated_by` 不变 |
| `ensure_defaults()` | store 的连接，自带事务 | 删除 deprecated key、插入缺失默认值、修复 system 行元数据，返回 `SeedReport` |
| `ensure_system_value_if_missing(key, value)` | store 的连接（自己的事务） | 没有这行时以这个值插入 system 行，返回 `Seeded::{Inserted, AlreadyPresent}`；值由 store 在事务里检查，有 dependency validator 才读已存行（#613）；自带事务就是调用下面的 `_in` |
| `ensure_system_value_if_missing_in(txn, key, value)` | 产品事务 | 同上的事务内形式（#1012）：插入随调用方事务提交或回滚，dependency validator 读的是 `txn` 里的行（含本事务未提交写入）；插入后补时间失败返回 `AfterInsert`，调用方必须回滚 `txn` |

store 连接的是 `ForgeReady` 的连接：从 reader 的 `ForgeReady` 连出来的 store 读 reader。需要和产品数据一起提交的写入只有 `_in` 形式，类型上要求事务。

**事务内读取**。不在事务里时用 `find` / `list_all`。持有事务时用 `find_in` / `list_all_in`：连接池读取会另取一个连接，看不到事务自己未提交的写入；SQLite 的写连接池只有一个连接，事务占着它，池读取会一直等这个连接，事务不结束就无法执行，直到连接池的获取超时让它失败。`_in` 读取不加锁：PostgreSQL / MySQL 上别的事务可以在本事务提交前改这一行；要按某个值决策再写，用 `lock_key_in`（SQLite 的写事务从 `BEGIN` 起持有写锁，期间没有别的写者）。例如 CLI 的 `config set` / `config import` 在写入事务里用 `list_all_in(txn)` 读当前配置，而不是在事务之前读。

**时间**（#286）：store 构造时从 `ForgeReady` 得到时钟（`Clock`），只在锁之后读。新插入的行（新 key 的 upsert、每个默认值）先以 epoch 作为 `updated_at` 写入，插入持有该行之后再读时钟补上时间（`Inserted::stamp`）：等过另一个事务插入同一 key 的写入，时间记在等待之后；补时间失败返回 `SystemConfigStoreError::AfterInsert`（行已写入，回滚事务）。更新已有行时在 `Locked` 见证之后读时钟，读数不可存返回 `SystemConfigStoreError::Clock`。`ensure_system_value_if_missing` 也一样（#273）：在自己的事务里用 `insert_locked` 插入，插入之后用 store 的时钟补 `updated_at`，补时间失败返回 `AfterInsert` 并回滚（什么都没留下）；`ensure_system_value_if_missing_in` 在调用方事务里走同一段逻辑，`AfterInsert` 时由调用方回滚 `txn`。

**值的上限**。三个后端上 config 值都最多 65 535 字节（`SYSTEM_CONFIG_VALUE_MAX_BYTES`，MySQL `TEXT` 的容量；PostgreSQL、SQLite 能存更多，但按同一上限拒绝）。`upsert` / `upsert_in`、`rewrite_value_in`、`ensure_system_value_if_missing` / `ensure_system_value_if_missing_in` 遇到更长的值返回 `SystemConfigStoreError::ValueTooLarge { key, max_bytes }`，什么都不写；产品把它映射成校验错误。唯一的例外：已存的超长值（PostgreSQL、SQLite 上的旧行）被 `rewrite_value_in` 原样保留时不算写入，也不报错，启动规范化不会因此失败。registry 的默认值超长是 registry 的错误，`ensure_defaults` 在事务之前返回 `InvalidRegistry`（来源是 `ConfigValueProblem::TooLarge`），不是 `ValueTooLarge`。

**写入**。`SystemConfigUpsert { value, visibility, sensitivity, updated_by }`，`value: StorageValue` 带着 key：registry 里的 key 按 registry 的元数据写成 system 行，`visibility` 被忽略；其他 key 是 `string` 类型的 custom 行，`visibility` 为 `None` 时保留原值（新行为 `private`）。`sensitivity`（#172 D6）只对 custom key 有效：对 system key 设置返回 `SensitivityOnSystemKey`；只能加不能去，对已敏感的行传 `NotSensitive` 返回 `SensitivityRemoval`，`None` 保留原值（新行为不敏感）。

**锁**（#172 D3）。配置行就是锁的载体：注册开关、签名密钥、并发上限、登录方式这类决策都依赖某个配置值，在同一个事务里先 `lock_key_in` 再按返回的值决策，第二个持锁者会等第一个提交，然后读到它提交的值。PostgreSQL / MySQL 用 `SELECT … FOR UPDATE`；SQLite 没有行锁，Forge 的写事务以 `BEGIN IMMEDIATE` 开始（`aster_forge_db::transaction`），事务从 `BEGIN` 起就持有数据库写锁，另一个写者（本进程或另一个进程）在自己的 `BEGIN` 上按 `busy_timeout` 等待；`lock_key_in` 另外对这一行做一次无变化的 `UPDATE`，不依赖事务怎样开始。等锁超时返回 `SystemConfigStoreError::Database`，其 `database_error_kind()` 是 `LockTimeout`，可重试。行不存在返回 `KeyNotFound`。所有 `_in` 方法（`list_all_in`、`find_in`、`lock_key_in`、`upsert_in`、`delete_custom_in`、`rewrite_value_in`、`ensure_system_value_if_missing_in`）的事务参数是 `txn: &impl aster_forge_db::transaction::InTransaction`：自己持有的事务传 `&txn`，`with_transaction` 回调里传 `txn`。

**跨域锁序**。涉及依赖校验的写入优先使用独立短事务。必须与审计等操作原子提交时，顺序是 **共享依赖锁 → 配置行 → 其他领域的锁**（各领域内部仍按自己的锁序）。第一步对带校验器的键调用 `lock_key_in`、`upsert_in` 或 `rewrite_value_in`，它们会在目标行之前隐式锁住 `aster_forge_system_config_lock` 的单行，首次使用时建行。不要先锁普通键、custom 行或账号等产品行再进入这一步。

`lock_key_in` 不执行校验。即使目标不存在（`KeyNotFound` / `NoRow`）、放弃改写（`Declined`）或丢弃锁见证，已取得的依赖锁也要等事务提交或回滚才释放。所有实例的这类事务共用一行，吞吐量受持锁时间限制；不要在锁内等待外部服务，提交后再发布通知。

依赖已存行的写入（已有 key 的 upsert、删除、改写）都先像 `lock_key_in` 一样锁住这一行，再按锁住的行判断，所以并发写入会等待事务结束，而不是被基于旧读取的决定覆盖：`upsert_in` 的敏感性检查、`delete_custom_in` 的 system 行保护和 `rewrite_value_in` 的改写都基于锁住的行。`ensure_defaults` 插入缺失的默认行，已有的行先锁住再修复元数据；播种从不清除敏感标记：registry 新声明的 key 如果原来是敏感的 custom 行，接管成 system 行后、以及之后每次播种都仍保持敏感，已脱敏的值不会因此开始显示。审计值按写入后返回行的 `is_sensitive` 脱敏，不按 registry 定义。

**key 按字节比较**。每个后端上 key 都按字节比较（MySQL 上 `key` 列是 `utf8mb4_0900_bin`），`SITE_NAME`、`site_name` 和 `site_näme` 是三行，查找、加锁、改写和删除都只命中拼写完全相同的那一行，deprecated key 也只删除列出的拼写。采用旧表时，旧表里按字节比较重复的 key（旧表丢了唯一索引时可能出现）会让导入在修改任何东西之前失败，并列出每个重复的 key（`LegacyImportError::DuplicateKeys`）；旧表里超过 65 535 字节的值（只有 PostgreSQL、SQLite 能存）同样让导入失败，错误点名每个 key、它的字节数和上限，运维在 `system_config` 里改短后重跑 migration（`LegacyImportError::TooLong`，导入从不截断值）。

### 错误

`SystemConfigStoreError` 是结构化错误（不是 `#[non_exhaustive]`，新增变体是 breaking change），key 作为数据携带，产品按变体映射，不解析 `to_string()`：

| 变体 | 产生路径 |
| --- | --- |
| `KeyNotFound { key }` | `lock_key_in`、`delete_custom_in`、`delete_any`（`test-support`）；`upsert` 冲突后两次都找不到行 |
| `SystemKeyDeletionForbidden { key }` | `delete_custom_in` 找到 system 行或当前 registry 已声明的键（包括旧 custom 行） |
| `UnregisteredSystemKey { key }` | `rewrite_value_in` / `ensure_system_value_if_missing` / `ensure_system_value_if_missing_in` 的 key 不在 store 的 registry 里（什么都没写） |
| `ForeignCheckedValue { key }` | `upsert*` 收到的 `CheckedValue` 不是 store 的 registry 造的（它带的 `RegistryId` 不同，包括同名 key 的另一个定义；什么都没写） |
| `RefusedValue(ConfigCoreError)` | 单值播种、改写、upsert 或新默认值与存量值的组合被拒绝。自带事务会回滚；`_in` 调用方必须回滚整个事务，不能在插入后忽略拒绝继续提交 |
| `RegisteredKeyAsCustom { key }` | `upsert*` 收到 store 的 registry 声明的 key 的 `CustomValue`（什么都没写） |
| `SensitivityOnSystemKey { key }`、`SensitivityRemoval { key }` | `upsert*` 的 `sensitivity` 被拒绝 |
| `ValueTooLarge { key, max_bytes }` | `upsert*`、`rewrite_value_in`（只在改写改变了值时）、`ensure_system_value_if_missing` / `ensure_system_value_if_missing_in` 的值超过 `SYSTEM_CONFIG_VALUE_MAX_BYTES`（三个后端相同；什么都没写）。产品映射成校验错误 |
| `InvalidRegistry(ConfigCoreError)` | `ensure_defaults` 时 registry 的默认值不能通过设置类型的写入检查或依赖校验，或超过 `SYSTEM_CONFIG_VALUE_MAX_BYTES`（来源是 `ConfigValueProblem::TooLarge`） |
| `Database(DbError)` | 数据库失败；`DbError` 是 `source()`，带重试分类。依赖锁行连续两次插入冲突时归为可重试的 `SerializationFailure`，应重试整个事务，不是配置键缺失；`Display`、`Debug` 和整条链都不带驱动文本（#305） |

```rust
fn map_store_error(error: aster_forge_config::system::SystemConfigStoreError) -> ProductError {
    use aster_forge_config::system::SystemConfigStoreError as E;
    match error {
        E::KeyNotFound { key } => ProductError::not_found(format!("config key '{key}'")),
        E::SystemKeyDeletionForbidden { .. } => ProductError::forbidden("cannot delete system configuration"),
        other => ProductError::internal(other),
    }
}
```

### 采用旧表

用 Forge 导出的 builder 建过旧表 `system_config` 的产品，旧 migration 改用 `aster_forge_config::system::legacy` 的冻结 builder（`create_system_config_table`、`create_system_config_key_unique_index`），再加一个产品 migration 调 `aster_forge_config::system::legacy::import().run(manager)`，把行原样搬进 `aster_forge_system_config` 并删掉旧表（有超过 65 535 字节的值时导入在任何修改之前失败并点名 key，见上文）（见 `aster_forge_db_migration` 文档“采用 Forge 表”）。

### 从 `aster_forge_db::system_config` 迁移

| 旧 | 新 |
| --- | --- |
| `aster_forge_db` feature `system-config`、`aster_forge_db_migration` feature `system-config` | `aster_forge_config` feature `store` / `migrations` |
| `aster_forge_config` feature `sea-orm` / `sea-orm-native-tls` | 删除（D7） |
| `system_config_migrations()` | `aster_forge_config::system::migrations()`（条目改名为 `m20261204_000001_system_config`，未发布过） |
| `LegacyImport::system_config()`、`legacy::create_system_config_*` | `aster_forge_config::system::legacy::{import, create_system_config_table, create_system_config_key_unique_index}` |
| `system_config::{Model, Entity, ActiveModel, Column}`、`StoredConfig` | `SystemConfigEntry`（多了 `namespace`、`updated_at`、`updated_by`）；entity 不再公开 |
| `SystemConfigDbBinding::new(&REGISTRY, DEPRECATED)` / `SystemConfigDbStore::new(db, ..)` / 自由函数 | `SystemConfigStore::connect(&ready, SystemConfigStoreConfig::new(&REGISTRY, DEPRECATED))` |
| `find_all` / `find_by_key` / `find_cursor`（`SystemConfigCursorSlice`） | `list_all` / `find` / `list_page`（`aster_forge_api::CursorPage<SystemConfigEntry, IdCursor>`） |
| `find_visible_custom(db, include_authenticated)` | `list_visible_custom(ConfigAudience)` |
| `lock_by_key(db, key)`，以及产品自己的无变化 `update_many` 锁 | `lock_key_in(txn, key)`，返回加锁后的行 |
| `upsert_prevalidated(db, request)` | `upsert_in(txn, request)` / `upsert(request)`；`SystemConfigUpsert` 多了 `sensitivity` |
| `delete_by_key` | `delete_custom_in(txn, key)` |
| 产品用 `ActiveModel` 改写存量值 | `rewrite_value_in(txn, key, rewrite)` |
| `ensure_defaults` + `delete_deprecated_keys` | `ensure_defaults()`（一个事务，返回 `SeedReport`） |
| `ensure_system_value_if_missing` | 同名，返回 `Seeded` |
| `present_system_config(model, ..)` / `PresentedSystemConfig::from_model` | `entry.present(..)` |
| `DbError::SystemConfig(SystemConfigError)`、`DbError::system_config_error()` | `SystemConfigStoreError` 的变体 |
| `SyncRuntimeConfig<system_config::Model>` | `SyncRuntimeConfig<Product>`（固定存 `SystemConfigEntry`；类型参数是 registry 的标记类型，#613） |

## API 值和展示脱敏

`ConfigValue` 是产品管理 API 可以直接复用的配置值类型：

```rust
use aster_forge_config::system::{ConfigValue, ConfigValueType};

let value = ConfigValue::from_storage(ConfigValueType::StringArray, r#"["a","b"]"#.to_string())?;
assert_eq!(value.to_storage_for_type(ConfigValueType::StringArray)?, r#"["a","b"]"#);
```

写入路径优先使用 `ConfigRegistry::value_to_storage_for_key()`，它会把 `ConfigValue` 按注册定义转成 store 要的 `StorageValue`，并执行结构校验、设置类型的写入检查和 dependency validator：

```rust
let value = CONFIG_REGISTRY.value_to_storage_for_key(
    runtime_config.as_ref(),
    key,
    &value,
)?;
```

如果产品正在实现更底层的 repository 或迁移逻辑，也可以单独使用 `ConfigValue::to_storage_for_type()`。

读取和列表展示路径用 `SystemConfigEntry::present()`，它是展示一个值的唯一方式（#613；原来的 `present_config_value()` 和 `ConfigValue::from_storage_lossy()` 已改为 crate 私有）：

```rust
let presented = entry.present(|error| {
    aster_forge_logging::warn!(error = error as &dyn std::error::Error, "invalid stored config value");
});
```

`present()` 的边界很明确：

- `is_sensitive=true` 时统一返回 `ConfigValue::String("***REDACTED***")`；
- 非敏感值按 `ConfigValueType` 从存储字符串解析；
- 如果历史数据里有 malformed JSON array，展示路径返回对应类型的空值，避免整个配置页打不开；
- 它不吞写入错误，产品保存配置时仍然必须走严格校验。

产品侧仍然负责 `ConfigValue` 到本地数据库 enum 的转换、权限判断、审计上下文和配置变更后的业务动作。不要为了“适配旧代码”再包一层等价的本地 enum。

审计详情里需要记录配置值时，使用同一套脱敏规则：

```rust
let audit_value = aster_forge_config::system::config_value_audit_string(
    value_type,
    stored_value,
    entry.sensitivity(),
    |error| aster_forge_logging::warn!(error = &error as &dyn std::error::Error, "invalid stored config value"),
);
```

使用 Forge 表的产品通过 `SystemConfigStore` 读写，产品 repository 只绑定 `CONFIG_REGISTRY`、deprecated keys、产品错误映射和权限语义，不复制 SeaORM entity 或等价 CRUD。管理 API 展示一条记录用 `SystemConfigEntry::present(on_invalid)`，得到已脱敏的 `PresentedSystemConfig`，产品 DTO 只负责 API schema 和字段裁剪。

### 单选枚举设置

单选的 `string_enum` 设置用 `aster_forge_macros::str_enum!` 声明（#519）：值逐个写出，其他字符串一律拒绝（`StrEnumError` 列出允许的值，不含输入），再加一行 `SettingValue`：

```rust
aster_forge_macros::str_enum! {
    /// Which renderer draws texture previews.
    pub enum TexturePreviewEngine {
        /// The 3D renderer.
        Skin3d => "skin-3d",
        /// The 2D renderer.
        Skin2d => "skin-2d",
    }
}

impl aster_forge_config::system::SettingValue for TexturePreviewEngine {
    const VALUE_TYPE: aster_forge_config::system::ConfigValueType =
        aster_forge_config::system::ConfigValueType::StringEnum;
}

aster_forge_config::define_config_registry! {
    pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [Textures];
}
aster_forge_config::define_config_group! {
    pub group Textures: ConfigGroup<Product>;
    /// The texture preview renderer.
    pub const TEXTURE_PREVIEW_ENGINE: TexturePreviewEngine =
        ("texture_preview_engine", || TexturePreviewEngine::Skin3d);
}
```

`str_enum!` 的 `FromStr` 只认精确的值：不 trim（`" skin-2d"` 被拒绝）。带空白存储的设置保留一层包装类型，在它的 `FromStr` 里用 `parse_single_string_enum_selection`（见下一节）。注意两者的差别：包装类型会先 trim，拒绝时返回 `ConfigValueProblem::NotAllowed`；去掉包装后改由 `str_enum!` 解析，不再 trim，拒绝时返回 `StrEnumError`，产品的错误映射要一并调整。

### String Enum 解析

`string_enum` 配置值存成普通字符串，例如 `"quality"`。产品的单选类型在 `FromStr` 里用
`parse_single_string_enum_selection()`：它先 trim，再把值交给产品自己的解析。数组等其它形态不会被拆开，原样交给 `parse` 失败后按未知值拒绝：

```rust
use aster_forge_config::ConfigValueProblem;

aster_forge_macros::str_enum! {
    /// A preview quality profile.
    pub enum PreviewProfile {
        /// Faster, lower quality.
        Fast => "fast",
        /// Slower, higher quality.
        Quality => "quality",
    }
}

/// The stored setting: a `PreviewProfile`.
pub struct StoredPreviewProfile(pub PreviewProfile);

impl std::str::FromStr for StoredPreviewProfile {
    type Err = ConfigValueProblem;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        aster_forge_config::system::parse_single_string_enum_selection(value, "fast or quality", |item| {
            item.parse().ok()
        })
        .map(Self)
    }
}

// Display 写回 self.0.as_str()；SettingValue::VALUE_TYPE 是 ConfigValueType::StringEnum。
assert_eq!(
    " quality ".parse::<StoredPreviewProfile>().unwrap().0,
    PreviewProfile::Quality
);
// 数组形态不是普通字符串，按未知值拒绝：
assert_eq!(
    r#"["quality"]"#.parse::<StoredPreviewProfile>().unwrap_err().to_string(),
    "must be one of: fast or quality"
);
```

Forge 只处理 trim 和拒绝文案这层共享格式。具体枚举值、默认值、错误映射和业务含义仍然留在产品类型。

### String Enum Set 解析

`string_enum_set` 配置值应该存成 JSON string array。产品侧仍然拥有具体 enum、默认集合和业务含义，Forge 只统一解析、unknown 检查、duplicate 检查，并按权威 enum 顺序返回，产品类型的 `Display` 就按这个顺序写回，API 输入顺序不会造成无意义 diff。

```rust
aster_forge_macros::str_enum! {
    /// An audited action.
    pub enum AuditAction {
        /// A configuration change.
        ConfigUpdate => "config_update",
        /// A sign-in.
        UserLogin => "user_login",
    }
}

// 在产品 `RecordedActions(Vec<AuditAction>)` 的 FromStr 里：
let actions = aster_forge_config::system::parse_string_enum_set_selection(
    r#"["user_login","config_update"]"#,
    "audit action",
    AuditAction::ALL,
    |item| item.parse().ok(),
)
.unwrap();

assert_eq!(actions, vec![AuditAction::ConfigUpdate, AuditAction::UserLogin]);
```

`parse` 认识、但不在权威顺序里的项也按 unknown 拒绝，不会被悄悄丢掉。

### String Array 解析

`string_array` 和 `string_enum_set` 的结构化校验由 `validate_storage_value()` 统一处理。字符串列表设置用 `ConfigKey<StringList>`；需要对每一项做 URL、域名、枚举或路径规范化时，产品类型在 `FromStr` 里先解析成 `StringList`，再逐项处理：

```rust
impl std::str::FromStr for PublicBaseUrls {
    type Err = PublicBaseUrlsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let aster_forge_config::system::StringList(items) = value.parse()?;
        items
            .iter()
            .map(|item| normalize_product_url(item))
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
    }
}
```

Forge 只保证输入必须是 JSON string array。数组项是否允许为空、是否去重、是否要求 HTTPS、是否支持 wildcard，都应该继续由产品类型决定。

解析失败的错误（`ConfigValueProblem`）只描述结构问题（非法 JSON 及其行列、实际的 JSON 类型、第一个非字符串元素的下标与类型），不引用值本身；key 由读取或检查它的 `ConfigKey` 加上。`serde_json` 的原始错误会嵌入值片段（例如被当成数组的裸字符串），而 email allowlist 这类配置值是个人数据，错误文本默认就是日志面。`ConfigValue::from_storage()`（以及展示与审计路径内部的 lossy 读取，错误以值类型为标签）和 `parse_single_string_enum_selection()` 的未知值拒绝同理；`parse_string_enum_set_selection()` 对未知或重复条目只报告下标。产品要向管理员展示具体是哪一项，应从它手里的配置值本身组装，而不是依赖错误文本。

## Runtime Config

Forge 只有一个 runtime cache：`SyncRuntimeConfig`（#613），使用标准库 `RwLock`，适合 request handler、middleware、policy builder、task registry 这类需要同步热读配置的路径。原来的 `AsyncRuntimeConfig` / `AsyncConfigSnapshot` 没有任何调用方，已删除；缓存也不再对行类型泛型（`RuntimeConfigRecord` 已删除），固定存 `SystemConfigEntry`。

`SyncRuntimeConfig` 只有一个构造入口 `SyncRuntimeConfig::load_at_startup(rows)`，它返回 `Loaded`（`DerivedConfig::new` 要的证明），`into_config()` 取出缓存；没有 `new()` / `Default`，所以不存在跳过启动加载的空缓存。测试用 `SyncRuntimeConfig::load_at_startup(Vec::new()).into_config()` 得到一个空缓存。

它保持一套 `requires_restart` 语义：如果 key 已经存在，之后收到 `requires_restart=true` 的更新会被忽略（整条记录保留，含标志位本身），直到进程重启后加载新值。这套语义由入站行的标志决定，对所有写入路径一致生效——单行 `apply`、全量 `SyncRuntimeConfig::replace`（包括 pub/sub 通知触发的权威 reconcile）；被保留的 key 不会出现在 reload diff 里，监听器不会收到"restart-only 值已变化"的假信号。删除不在这套保护内：`remove` 和全量重载中消失的 key 都立即生效。

产品如果保留本地 runtime，也应该保持同样语义，避免配置在不同服务中表现不一致。

### 类型化的运行时设置

每个运行时设置都按一个类型读写（#478、#512）：`aster_forge_utils::setting` 的 `Bounded<B>`（范围内的整数，范围由标记类型给出；Forge 自带 `Positive`、`NonNegative`）、`Switch`（`true/1/yes/on`、`false/0/no/off`）、`FiniteF32`，Forge 自己的设置类型（`aster_forge_auth::tokens::TokenLifetime`、`aster_forge_mail::SmtpPort` 等，同一个 `Bounded`），只接受 `true`/`false` 的 `bool`，`String`，`MultilineText`，`StringList`，或产品自己实现 `SettingValue` 的类型。原来按数字类型分的 `read_*`、`parse_*`、`normalize_*_config_value` 和 `ConfigValueLookup::first_refusal` 已删除：它们对非法值静默退回默认值，启动时也一样。#478 的 `read_parsed` / `normalize_parsed` 也已删除（#512）：key、类型和默认值每次调用各写一遍，读和写可能不一致。

- **读取**：`KEY.read(lookup) -> Result<T, ConfigReadError>`。没有存储值时返回默认值；存储值解析不了时返回 `ConfigReadError`，`Display` 只写 key（`the stored value of <key> is invalid`），类型的解析错误是 `source()`（例如 `SettingError`：哪个设置、允许的范围），从不包含存储的文本。它不记日志。打印给运维时要打印整条错误链，只有 key 看不出该怎么改。
- **保存**：registry 的写入检查（`normalize_value` 等）把值解析成 `T`，存 `T` 的 `Display`（` 30 ` → `30`，`["a", "b"]` → `["a","b"]`），存下的值总能被 `read` 读回。解析不了时返回 `ConfigCoreError::InvalidTypedValue`，带 key，解析错误是 source。registry 先按定义的类型做结构检查：boolean 类型的定义只接受 `true` / `false`（去掉首尾空白后解析，`bool` 和 `Switch` 都能读），所以 `Switch` 设置也只会存 `true` / `false`。
- **规则**：存储的值解析不了时，**启动时拒绝启动**，错误写明 key；**运行中重新加载时**保留上一个有效值，每个被拒的值记一次 WARN，恢复后记一次 INFO。这由下面的 `DerivedConfig` 实现，产品不再自己写。

```rust
use aster_forge_auth::tokens::TokenLifetime;
use aster_forge_config::system::{ConfigReadError, SyncConfigSnapshot};

aster_forge_config::define_config_registry! {
    pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [Auth];
}
aster_forge_config::define_config_group! {
    pub group Auth: ConfigGroup<Product>;
    pub const AUTH_ACCESS_TOKEN_TTL_SECS: TokenLifetime =
        ("auth_access_token_ttl_secs", || DEFAULT_ACCESS);
    pub const AUTH_REFRESH_TOKEN_TTL_SECS: TokenLifetime =
        ("auth_refresh_token_ttl_secs", || DEFAULT_REFRESH);
}

fn token_lifetimes(values: &SyncConfigSnapshot<Product>) -> Result<TokenLifetimes, ConfigReadError> {
    Ok(TokenLifetimes {
        access: AUTH_ACCESS_TOKEN_TTL_SECS.read(values)?,
        refresh: AUTH_REFRESH_TOKEN_TTL_SECS.read(values)?,
    })
}
```

### 派生值 `DerivedConfig`

每个请求都要用、又要从几个 key 解析出来的值（认证 policy、CORS policy）放进 `DerivedConfig<D>`（#449），不要每次请求重新解析，也不要自己在 `reload` / `apply` / `remove` 里手动重建。构建函数是 `fn(&SyncConfigSnapshot<R>) -> Result<D, ConfigReadError>`（`R` 是缓存的 registry；`DerivedConfig<D>` 本身没有 `R`），用 `ConfigKey::read` 读设置；不会失败的构建直接返回 `Ok`。

```rust
struct RuntimeConfig {
    values: Arc<SyncRuntimeConfig<Product>>,
    token_lifetimes: DerivedConfig<TokenLifetimes>,
}

impl RuntimeConfig {
    // 启动时第一次加载：存储的值解析不了就拒绝启动，错误写明 key。
    async fn load_at_startup(store: &SystemConfigStore) -> Result<Self, AppError> {
        let loaded = SyncRuntimeConfig::load_at_startup(store.list_all().await?);
        Ok(Self {
            token_lifetimes: DerivedConfig::new(&loaded, token_lifetimes)?,
            values: loaded.into_config(),
        })
    }

    // 之后的加载：保留上一个有效值，不需要 Loaded。
    async fn reload(&self, store: &SystemConfigStore) -> Result<Vec<RuntimeConfigChange>, AppError> {
        Ok(self.values.replace(store.list_all().await?))
    }
}

let lifetimes: Arc<TokenLifetimes> = runtime.token_lifetimes.get(); // 运行中被拒的值保留上一个有效值
```

- 只能从启动时加载的配置创建：`SyncRuntimeConfig::load_at_startup(rows)` 返回 `Loaded`（配置 crate 外无法构造），`DerivedConfig::new(&loaded, build)` 是唯一的构造方式，立即用加载的行构建；有解析不了的值就返回 `ConfigReadError`，产品拒绝启动。之后的加载都是对 `loaded.into_config()` 返回的缓存 `replace`，不需要 `Loaded`。所以不存在“忘了启动检查”的路径。
- 配置和构建函数在创建时绑定，一个派生值不会被喂两份配置或两个函数。
- `get()` 直接和 `SyncRuntimeConfig` 比较 revision，不依赖通知：改了值的 `replace` / `apply` / `remove` 返回之后，后续每次 `get()` 都来自新配置，或者在新值被拒时是上一个有效值。它不会比进程内配置更旧；进程内配置本身因漏掉跨进程通知而变旧，不归它管。
- 只有这些调用报告的变更才算：只动了 `updated_at` / `updated_by` 的 row，和等待重启的变更，都不触发重建。
- 值总是存在它所用快照的 revision 之下。构建期间又有变更时，下一次 `get()` 会再构建。
- 同时遇到变更的读者等同一次构建，所以拒绝每次变更只记一次。等待期间不返回旧值：被收紧的设置不能在变更之后继续生效。构建时不持有配置的锁，不影响其他读写。
- 运行中构建被拒时，保留上一个有效值，并记在新 revision 之下，下次变更前不再构建。每个被拒的存储值（key 加存储的文本）记一次 WARN，只带 `key`，从不带值；同一个被拒的值遇到别的变更不再 WARN，换成另一个非法值会再 WARN。被拒期间的每次其他变更（构建可能读、也可能不读它）记一条 INFO `runtime config changed while a refused value keeps the last good one in use`，带被拒的 key。每个 `DerivedConfig` 各自报告：两个派生值都读同一个非法 key 时各记一次。错误链（类型的解析错误可能是产品的）用 `EscapedChain` 记在 DEBUG。之后第一次构建成功记一次 INFO `runtime config accepted again`。构建在第一个被拒的值处停止，所以第二个非法值要在第一个修好之后才报告。
- 构建函数里 panic 会传到执行它的那次调用，什么都不存；下一次 `get()` 重新构建。非法值要返回 `ConfigReadError`，不要 panic。
- 跨键的组合拒绝（各键单独合法、放在一起非法，比如 CORS 的 wildcard + credentials，交给内核的 `CorsGrant::new`）用公开的 `ConfigReadError::refused(key, source)`（#933）：`key` 写运维改哪个设置能解除拒绝，`source` 带可操作的规则文本。它和 `ConfigKey::read` 的错误遵循同一份契约——`Display` 只写 key（`the stored value of <key> is invalid`），从不带存储的文本，规则在 `source()` 里。
- 构建函数是 `fn` 指针，不捕获任何状态，派生值只取决于传入的快照，由编译器保证。它不能经由 static 直接或经由另一个 `DerivedConfig` 间接 `get()` 自己：会等待自己，互相 `get()` 的两个派生值会让两个读者死锁。共用的中间值写成两边都用快照调用的函数。

`replace` 和 `apply` 在 DEBUG 级记录 `changed` 和 `restart_required`（等重启才生效的变更数），在 TRACE 级记录 key 名，从不记录值。Reload / reconcile 失败按故障区间记录：第一次 WARN（`operation` 为 `reload`、`reconcile`、`periodic_check` 或 `reload_retry`，产品错误用 `EscapedChain` 转义），之后 DEBUG，清掉待办工作的那次成功（读取失败之后则是下一次成功的检查）记 INFO `runtime config reload recovered`。订阅断线由 `aster_forge_events` 在 `event_subscription{subscription="config_reload"}` span 里只记一条 WARN；config 自己的连接状态转换只记 DEBUG。

一个设置只有一种读法：`ConfigKey::read`（#478、#512、#613），它把存储的字符串解析成设置的类型。`ConfigKey<T, R>::read` 接收同一个 registry 的 `ConfigValueLookup<R>`：`SyncRuntimeConfig<R>`、`Arc<SyncRuntimeConfig<R>>`（产品的缓存通常包在 `Arc` 里，直接传 `runtime_config.values()`，不需要 `.as_ref()` 或 `&**`，#975）、`SyncConfigSnapshot<R>`；测试数据（`HashMap<String, String>`、`BTreeMap<String, String>` 或 `Fn(&str) -> Option<String>` 闭包）要经 `REGISTRY.lookup(data)` 包一层，这样测试里也照样检查 registry。跨字段校验（`ConfigDependencyValidator<R>`）拿到的是 `&dyn ConfigValueLookup<R>`，读兄弟设置同样用 `ConfigKey::read`。

`ConfigValueLookup` 是密封的：取存储字符串的方法要一个只有本 crate 能构造的参数，所以产品既不能调用它读原始字符串，也不能为自己的类型实现它（`compile_fail,E0603` doctest 证明 `Seal` 在 crate 外叫不出来）。缓存和快照上也没有 `get(key)` / `get_model(key)` / `values()`；原来的 `get_bool` / `get_u64` / `get_i64` / `get_*_or` 早已删除。产品原来为自己的 `RuntimeConfig` 实现的 `ConfigValueLookup` 删掉，直接传 `SyncRuntimeConfig<Product>` 或它的 `Arc`；“上一个有效值”用 `DerivedConfig`，不要自己写。

产品侧仍然保留：

- key 常量；
- 默认值常量；
- 设置的范围标记类型（`impl Bounds`）；
- 复杂枚举或结构化配置解析；
- 配置项对应的业务含义。

## Reload 通知

reload 通知只带信号，不携带配置值。产品在写入提交之后通过 `ConfigSyncRuntime` 发布，消息的 namespace 和发出它的实例由 runtime 填：

```rust
// The write committed: tell the other instances which keys to reload.
config_sync.publish_reload(["site_name"]).await?;
```

消息只有 namespace、发出它的实例（`origin_runtime_id: RuntimeId`）和变化的 key。原来的 `source`（`ConfigNotificationSource`）没有接收方读过，已删除（#613）；订阅收到的直接是 `ConfigReloadMessage`，不再包一层只有一个变体的 `ConfigChangeEvent`。`ConfigReloadMessage::decode` 在解析前拒绝超过 `MAX_RELOAD_MESSAGE_BYTES`（1 MiB）的 payload，返回 `ConfigCoreError::ReloadMessageTooLarge { max_bytes }`，不解码也不回显内容；合法消息的 key 是 registry 里的短 key，远小于上限。每个 Redis 订阅跳过所有解码失败的消息（包括超限），连续失败只在第一条记 WARN，后续记 DEBUG；下一次成功解码记一次 INFO，再按 namespace 和 origin 过滤。解码状态与传输断线、回调失败各自独立。

订阅只在本 crate 内读（#613）：`ConfigNotification::recv` 和 `ConfigSyncRuntime::notifier()` 是 crate 私有的，读通知的只有 `ConfigSyncRuntime::reload_subscription`（带 check 和 reconcile，#455），产品写不出自己的 reload 循环。`ConfigChangeNotifier::subscribe` 留在 trait 上，但它返回的 `ConfigNotification` 在 crate 外读不了；产品的提交通知测试用 `aster_forge_config::testing::ScriptedConfigNotifier`（feature `test-support-notification`，`test-support` 隐含它）：记录成功发布的 `ConfigReloadMessage`（`published()`）、计数每次 publish 尝试（`publish_attempts()`），`fail_next_publishes(n)` 让接下来 n 次发布失败、`fail_all_publishes()` 让所有发布失败（错误为 `ConfigNotificationError::ChannelClosed`，失败的尝试不记录），`subscribe` 固定返回 `ChannelClosed`。测试要看一次写入发布了什么，用 `InMemoryConfigNotifier::published()`（同一 feature）：返回 `PublishedReloads`，`next().await` 等下一条，`try_next()` 只取已发布的。产品测试只命名 namespace 时用 `ConfigSyncRuntime::disabled_for(namespace)`（同一 feature）。收到通知的进程应该从权威存储重新加载配置，而不是信任消息里的旧值。这个设计避免 pub/sub 丢包、乱序或 stale payload 直接覆盖本地快照。

`publish_reload` 在没有订阅者时返回 `Ok`：配置变更本身已经成功，单进程部署不起订阅 worker 是合法形态（Redis PUBLISH 对零接收者本来也不报错，两种 notifier 语义一致）。

`redis-pubsub` feature 下可以用：

- `RedisConfigChangeNotifier`

Redis 连接、单次 subscription、断线状态、退避、jitter 和 shutdown cancellation 由 `aster_forge_events` 提供。`aster_forge_config` 只负责 `ConfigReloadMessage` 编解码、namespace/origin 过滤、reload 观测，以及每次 `Connected` / `Recovered` 后的权威 reconcile。

如果产品需要完整订阅循环，优先使用：

- `ConfigSyncBackend`（`Disabled` / `Redis`）
- `ConfigSyncConfig`（`endpoint` 是 `aster_forge_utils::url::CredentialedUrl`）
- `ConfigSyncRuntime`（`new(namespace, runtime_id, notifier)` / `disabled(namespace, runtime_id)`）
- `build_config_sync_runtime(config, namespace, runtime_id)`
- `ConfigReloadObservation`（`ConfigReloadSource`、`ConfigReloadStatus`）
- `ConfigReloadObserver`
- `aster_forge_events::EventConnectionObservation` / `EventConnectionObserver`（连接状态观测）
- `ConfigCheck` / `CONFIG_CHECK_INTERVAL`
- `ConfigSyncRuntime::reload_subscription(check, reconcile, reload)` → `ConfigReloadSubscription`

常规产品接入应该直接持有 `ConfigSyncRuntime`。它把 namespace、进程级 runtime ID、backend notifier、reload 发布和订阅 worker 绑定在一起，产品侧只需要：

1. 启动时调用 `build_config_sync_runtime(&config.config_sync, PRODUCT_NAMESPACE, runtime_id)`。namespace 是产品的反向域名 `ReverseDns`（产品的那个常量，例如 `com.astercosm.drive`），不接受字符串；`ConfigSyncRuntime::namespace()` 和 `ConfigReloadMessage.namespace` 都是这个类型，解码 payload 时会校验，namespace 不合法的消息解码失败。`runtime_id` 是进程启动时生成一次的 `RuntimeId`（与 runtime lease 的 owner、mail outbox 的 `claimed_by` 同一个值），消息里的 `origin_runtime_id` 也是 `RuntimeId`，解码时校验。
2. 本地配置写入成功后调用 `runtime.publish_reload(keys).await`。
3. 后台任务中运行唯一的订阅入口 `runtime.reload_subscription(check, reconcile, reload)`，可选 `.reload_observer(..)` / `.connection_observer(..)`，最后 `.run(shutdown).await`。三个参数都是必填的，所以没有不带定期检查和自愈的订阅：`check` 是 `ConfigCheck { store, cache }`，供下面的定期检查使用，`store` 传连接 writer 的 `SystemConfigStore`（它实现了 `AsyncConfigStore`），`cache` 传回调写入的那个 `SyncRuntimeConfig` 或它的 `Arc`（`&Arc<SyncRuntimeConfig<R>>` 直接强转为 `&dyn CheckedCache`，#975）；`reconcile` 从产品自己的权威存储全量加载 runtime snapshot，并清理所有派生缓存；`reload` 处理真实 pub/sub 通知和检查发现的变化，并可以按 `replace` 返回的变更做精细缓存失效。
4. 如果产品启用了 metrics，分别把 `ConfigReloadObservation` 和 `aster_forge_events::EventConnectionObservation` 映射到产品 recorder。

`[config_sync].backend` 是 `ConfigSyncBackend`：只接受 `"disabled"`（默认）和 `"redis"`。其他任何值（包括原来被当成关闭的 `""` 和 `"none"`、大小写或空格不同的写法）读取配置时就拒绝启动，错误是 `config_sync.backend must be "disabled" or "redis"`，不含配置里的值（#613）。产品构造静态配置或测试数据时用 `ConfigSyncBackend::Disabled` / `ConfigSyncBackend::Redis`。

`ConfigSyncConfig.endpoint` 是 `aster_forge_utils::url::CredentialedUrl`（untagged，#626 取代了 `ConfigSyncEndpoint`），两种写法都是正常配置：完整的 Redis URL 字符串，
或者用结构化模式写原始凭据：

```toml
[config_sync]
backend = "redis"
endpoint = { base_url = "redis://cache.example:6379/0", username = "app", password = "RAW_PASSWORD" }
```

没有 `topic` 配置项。reload topic 是 `<namespace>.config_reload`（产品传给 `build_config_sync_runtime` 的 namespace），Redis channel 由它和 endpoint 的逻辑库号推导（`RedisEventBus::channel()`，例如 `com:astercosm:drive:config_reload:db2`）：Redis Pub/Sub 不按库号隔离而缓存按库隔离，所以共用一台 Redis 的两个部署靠各自的库号互不干扰，部署的隔离设置只有 endpoint URL。不支持 Redis Cluster（Forge 没有启用 redis-rs 的 cluster 客户端）。无论从哪个来源设置了 `[config_sync].topic`（配置文件，或产品的环境变量映射，例如 `ASTER__CONFIG_SYNC__TOPIC`；任何值，包括旧的默认值 `aster.config_reload` 和 `null`），读取配置都会失败，错误说明 `remove [config_sync].topic from the configuration file and the environment (such as ASTER__CONFIG_SYNC__TOPIC): the reload channel is derived from the product namespace and the Redis database of config_sync.endpoint`，不会被静默忽略。namespace 太长、使 `<namespace>.config_reload` 超过 128 字节时，构建 runtime 返回 `ConfigCoreError::ReloadTopic`：这是产品常量的错误，不是配置错误，产品在测试里断言 `PRODUCT_NAMESPACE.join("config_reload")` 成功，不让它留到启动时。产品的其他 Pub/Sub topic 用同一套命名：`PRODUCT_NAMESPACE.join("<name>")` 交给 `RedisEventBus`，不要自己拼 channel。消息里的 namespace 随产品的反向域名改变：旧版本实例发出的 `aster_drive` 消息解码失败，按上述连续失败规则记录（`failed to parse Redis config reload message`），不算作 `IgnoredNamespace`；旧实例也会把新实例的消息当作别的 namespace 忽略，而且 channel 名也变了。所以接入这一版要先停掉所有实例再升级。

产品负责 TOML、环境变量和 Secret 的字段来源及优先级，然后映射为完整 URL 或结构化模式。
Forge 不感知产品环境变量名。两种写法都经 `RedisConfigChangeNotifier::open(&endpoint, "config_sync.endpoint", topic)`
→ `aster_forge_events::RedisEventBus::open` → `CredentialedUrl::resolve`，因此 cache、events 和 config-sync 不会
各自维护一份 URL encoding 逻辑。`backend = "redis"` 时空白 endpoint 在校验和构建 runtime 时都被拒绝，错误写出配置键。endpoint 的 `Debug` 脱敏，reload 观测和 health detail 也不应
包含连接串。
结构化 endpoint 的 username/password 只用于反序列化与连接构造；再次序列化配置时仅保留
`base_url`，避免 Secret 被写入配置快照或管理接口输出。

`ConfigSyncRuntime` 只有两个构造函数（#613）：`new(namespace, runtime_id, notifier)` 和 `disabled(namespace, runtime_id)`，测试用 `RuntimeId::generate()` 和 `InMemoryConfigNotifier`。原来的 `disabled_for_test`、`with_notifier_for_test`、`disabled_with_runtime_id` 和 `build_config_sync_runtime_with_runtime_id` 已删除。

唯一的 reload 路径是 `ConfigSyncRuntime::reload_subscription`（带检查和 reconcile，#455）。原来公开的 `ConfigReloadWorkerConfig`、`handle_config_reload_notification()`、`ConfigSyncRuntime::worker_config()` 是一条不带检查和 reconcile 的 reload 路径，已改为 crate 私有；只转发 `ConfigReloadMessage::decode` 的 `decode_config_reload_transport_payload()` 已删除。

这组 API 负责统一静态 config shape、backend factory、namespace/topic 默认值、过滤 namespace、忽略本进程发出的消息、调用产品传入的 reload 回调。底层通过 `aster_forge_events::supervise_event_subscription()` 在订阅建立失败或运行中断线后使用有界指数退避和 50%-100% 抖动自动重连；重连等待、正在建立订阅和接收循环都响应 shutdown cancellation。

"断线"覆盖三类事件，supervisor 对它们统一走"观测 `disconnected` → 退避 → 重新订阅 → reconcile"的路径：

1. 订阅建立失败（例如 Redis 连接被拒）。
2. transport 流报错或结束（例如 Redis 连接被重置）。
3. 本地广播通道 lag：接收方处理跟不上、堆积事件超过通道容量被丢弃。

退避参数：250ms 起始、30s 上限、50%-100% 抖动；订阅稳定运行 30s 后失败计数重置。events 订阅 supervisor 只在 shutdown cancellation 时退出——单次 reload 失败、reconcile 失败、广播 lag、Redis 抖动都不会杀死 worker，避免一次故障让跨进程配置同步永久瘫痪。如果这个 supervisor 在 shutdown 前意外结束，或它发 update 的通道提前关闭，`ConfigReloadSubscription::run` 记一条 WARN（重复 DEBUG，恢复 INFO），按同一套有界抖动退避用同一个 notifier source 重启监督任务，reload 与周期检查在重启前后继续运行，不会静默停在旧配置上（#506）。

订阅在每次订阅成功后调用一次 `reconcile`，因此启动竞态和 Pub/Sub 断线期间丢失的通知（包括 lag 丢弃的事件）都由权威数据库全量加载补齐。Redis Pub/Sub 不重放历史消息；reconcile 是最终状态修复机制。

订阅一直正常时通知也可能丢失：发布方提交后、发布前退出，或每次发布都失败。所以订阅还会定期比较 `store` 和 `cache`（#455）：

- 一次检查结束到下一次开始最多等待 `CONFIG_CHECK_INTERVAL`（180 秒，每次取 80%-100% 抖动），不管 transport 是否连接。数据库可读、worker 没有在执行其他回调时，已提交但没有通知的修改最迟在这个时间（加上读取和 reload 的耗时）内生效。
- 每次检查是一条读取全部配置行的查询，再和进程内的 `cache` 比较：`SyncRuntimeConfig::replace` 会报告的 key 才算变化。新增、修改和删除都能发现；只有 `updated_at` / `updated_by` 变化、或要等重启才生效的修改不算。改动已生效、随后被撤销而撤销的通知丢失时也能发现。不用 `MAX(updated_at)`：删除不留时间戳，行的时间又来自写入实例的时钟，可能落后于其他实例。
- 有变化时用变化的 key 调用一次 `reload` 回调（origin 是本实例的 runtime ID），不调用全量 `reconcile`。没有变化时不调用任何回调。
- `cache` 必须原样保存所有配置行；过滤或改写过的缓存每次检查都会有差异，每次都会 reload。
- 收到某个 key 的通知后全量加载，也会让其他 key 丢失的修改生效，之后的检查就看不到差异。所以派生缓存要按 `replace` 返回的变更失效（或用会自己比较配置的派生值），不能只看 `message.keys`。
- 检查也看不到派生状态本身。要在 `replace` 之后从 `cache` 构建派生状态，并和 `replace` 放在同一把锁里；否则并发的本地写入可能让派生状态比 `cache` 更旧。
- 读取失败时不调用任何回调，只退避重试检查本身（与下面的重试相同的延迟范围）：什么都没有漏掉，数据库不稳定时也不该触发产品的全量 `reconcile`。`reload` 回调失败则和其他 reload 失败一样，转为待校准状态并退避重试全量 `reconcile`；待校准期间不检查。
- `config_sync` 关闭时不读取。产品自己的非配置表状态（例如 Drive 的存储拓扑）不在检查范围内。

reload 或 reconcile 读取失败后，supervisor 保留一个待校准状态并重试全量 `reconcile`，无需新通知或重连。读取重试与 transport 重连分别计数，使用相同的 250ms 起始、30s 上限和 50%-100% 抖动；连续通知不会推迟既有重试或重置退避。只有全量 reconcile 成功才清除待校准状态，后续单个 key 的 reload 成功不能证明此前遗漏的配置和派生缓存全部恢复。恢复连接时成功的 reconcile 也会清除既有重试。

重试始终在原有 worker 内串行执行，不创建额外后台任务。shutdown 会中断重试等待及正在执行的 reload/reconcile future；产品回调必须允许取消、重复读取和部分工作完成后的再次执行。重试不会伪造 transport 连接状态，reconcile 不产生 pub/sub reload 观测。

transport 收到的原始 payload 用 `ConfigReloadMessage::decode` 解码。解析失败不会结束订阅，也不会交给 reload 回调。

### Reload 观测

`ConfigReloadObservation` 是 reload worker 发出的低基数观测事件。它包含：

- `source`：`ConfigReloadSource::Notification`（收到通知，标签 `pubsub`）或 `PeriodicCheck`（定期检查发现变化，标签 `periodic_check`；没有变化时不产生观测）。
- `decision`：`reloaded`、`ignored_namespace` 或 `ignored_origin`。
- `status`：`ConfigReloadStatus::Ok` 或 `Error`（标签 `ok` / `error`）。

三个字段都是枚举，`as_label()` 给出稳定的 metrics 标签。连接状态的观测直接用 `aster_forge_events` 的 `EventConnectionObservation` 和 `EventConnectionObserver`（`backoff` 是 `Duration`），config 不再有自己的翻版（#613）。
- `changed_keys`：消息中声明的 key 数量，不包含 key 名称。
- `duration_seconds`：处理该通知的耗时。

Forge 不直接依赖 `aster_forge_metrics`，避免 config crate 反向绑定具体 metrics surface。产品侧可以传入实现
`ConfigReloadObserver` 的 recorder adapter，也可以直接传闭包：

```rust
let metrics = state.metrics().clone();
let reload_observer = move |observation: aster_forge_config::system::ConfigReloadObservation| {
    metrics.record_config_reload(
        observation.source.as_label(),
        observation.decision.as_label(),
        observation.status.as_label(),
        observation.changed_keys,
        observation.duration_seconds,
    );
};
let connection_metrics = state.metrics().clone();
let connection_observer =
    move |observation: aster_forge_events::EventConnectionObservation| {
        connection_metrics.record_config_sync_connection(
            observation.state.as_label(),
            observation.reconnect_attempt,
            observation.backoff.as_secs_f64(),
        );
    };

runtime
    .reload_subscription(
        ConfigCheck {
            store: &system_config_store, // 连接 writer
            cache: runtime_values,       // 回调写入的 Arc<SyncRuntimeConfig<Product>>，直接传（#975）
        },
        move || {
            let state = state.clone();
            async move {
                state.runtime_config().reload(state.writer_db()).await?;
                product_state.invalidate_all_derived_config_caches();
                Ok(())
            }
        },
        reload_callback,
    )
    .reload_observer(&reload_observer)
    .connection_observer(&connection_observer)
    .run(shutdown)
    .await?;
```

连接 observer 的 `state` 只有 `connected`、`disconnected`、`reconnecting` 和 `recovered` 四种稳定值；`reconnect_attempt` 与 `backoff_seconds` 是观测字段，不应作为高基数 label。首次连接和每次恢复都会执行 reconcile。若 reconcile 本身失败，supervisor 会记录 warning、保持当前订阅并安排独立的读取重试，后续通知仍可继续触发 reload。

观测事件不会把配置 key 放进 label。key 名称只能出现在 debug 日志或审计详情里，不能进入 Prometheus label，否则多项目接入后 cardinality 会失控。

## 错误边界

Forge 返回 `ConfigCoreError`。它遵守 #307 的错误约定：`Display` 是固定文本，只含配置 key、设置名和违反的规则，
从不含配置值；被包装的原因是类型化的 `source()`，没有携带消息文本的变体。产品侧应该在 service/API 边界按变体映射为自己的错误类型和错误码：

- `InvalidValue { key, problem: ConfigValueProblem }`：运行时配置值违反 Forge 的值规则（正整数、范围、布尔、JSON 字符串数组、枚举选择等），通常映射为 400 validation error。`problem` 是可匹配的枚举，可用于本地化文案。
- `InvalidStorageValue { value_type, problem }`：在不知道 key 的层级（`validate_storage_value`、`ConfigValue::to_storage_for_type`）按声明类型拒绝；经 registry 时同样的拒绝会带上 key 报成 `InvalidValue`。
- `InvalidTypedValue { key, source }`：值解析不成设置的类型（#512，#510）。和 `InvalidValue` 一样是 validation error（通常 400），不是服务端错误；source 是类型的解析错误（`SettingError`、`ConfigValueProblem` 或产品类型自己的错误），只写规则不写值，产品不需要认识 Forge 的设置错误类型就能分类。
- `RejectedValue { key, source }`：产品的依赖校验器拒绝了值，source 是产品自己的错误（用 `ConfigCoreError::rejected_value(key, error)` 构造），映射时 `downcast_ref` 取回产品错误和它的文案。
- 构造辅助：`ConfigCoreError::invalid_value_of(key, problem)` 直接构造带 key 的 `InvalidValue`；`for_key(key)` 把无 key 的 `InvalidStorageValue` 变成带 key 的 `InvalidValue`（其他错误原样返回）；`From<ConfigReadError> for ConfigCoreError` 把 `ConfigKey::read` 的失败转成带 key 的 `InvalidTypedValue`（source 是解析错误），写检查或校验器可以直接 `?` 传播而不会丢 key。
- `UnknownKey { key }` 可以映射为 404 或 400，取决于产品 API 语义；key 来自请求，只在字段里，不进 `Display`。
- `InvalidDefinition { key, problem }`：registry 定义本身有问题（空 key、重复 key、未允许的 category），是产品接线错误。
- `InvalidSetting { field, problem: ConfigSettingProblem }`：Forge 自有的静态配置设置被拒绝（例如 `config_sync.endpoint`、`cache.backend`、`observability.*`）；`InvalidSection { section, source }`：一个配置段用它自己的错误类型拒绝（`database` 的 `DbConfigProblem`、`logging` 的 `LoggingConfigError`、`task consumer` 的 `TaskCoreError`，或产品段用 `ConfigCoreError::invalid_section` 包装自己的错误）；`Load(LoaderError)`：`load_config` 的 loader 失败。这三种都应在启动时让服务拒绝启动，并用 `operator_detail()` 把完整原因打印给运维（只到 stderr 或启动日志）。
- `Store(source)` 和 `Notification` 通常是内部错误或服务不可用。`Store` 由产品的 reload/store 回调用 `ConfigCoreError::store(error)` 构造，source 是产品错误。`Notification(ConfigNotificationError)` 的 `Display` 固定为 "config notification failed"，source 是传输层自己的 typed 错误（#307）：`ChannelClosed`（内存 notifier 的 broadcast 通道关闭）与 `ChannelLagged { skipped }`（订阅者落后、丢了 `skipped` 条通知）各有固定文本，或 `Redis(RedisEventBusError)`（feature `redis-pubsub`），后者里的 `RedisDriverError` 用 `is_unavailable()` 判断 Redis 是否不可达。`ConfigNotificationError::is_unavailable()`（#998）把这件事收在一个方法里：publish/subscribe 的 `RedisDriverError::is_unavailable()` 为真时为真，通道关闭/落后、`Open`、负数据库选择和流结束都为假；产品据此把 true 映射为可重试 503，其余映射为内部错误，不用 downcast。整条链都不含 URL、密码或 Redis 回复。测试里伪造通知失败用 `ConfigNotificationError::ChannelClosed.into()`。
- `Json(JsonCodecError)` 通常是 validation error，除非发生在内部序列化路径。serde_json 的原文可能引用输入，所以 source 是脱敏的 `aster_forge_utils::json::JsonCodecError`：只显示方向、类别和行列号，原文只能经 `serde_error()` 取，不要记日志。
- `ReloadMessageTooLarge { max_bytes }`：reload payload 超过 `MAX_RELOAD_MESSAGE_BYTES`（1 MiB），解析前就拒绝；`Display` 只含上限，不含 payload。Redis 订阅按普通解码失败处理并跳过。

不要把 Forge 的错误类型直接暴露成产品公开 API contract。

## 测试要求

接入时至少覆盖：

- registry key 唯一。
- 每个 category 都在产品允许列表中。
- deprecated key 不与 active definition 重叠。
- 检查全默认组合、存量值与缺失默认值混合、冲突整批回滚、元数据修复和重复播种；区分 `InvalidRegistry` 与 `RefusedValue`。
- 验证旧 custom 行在接管前就受保护、普通 custom 可独立删除、带校验器的缺行仍持有依赖锁，以及 Redis 连续解码失败与恢复的日志顺序。
- system row metadata repair 不覆盖已有 value。
- 依赖配置值的决策在同一个事务里先 `lock_key_in`，并按它返回的值决策。
- API value 到 storage 的类型转换。
- custom config visibility 可修改，system config visibility 不可修改。
- 跨字段校验，例如 CORS `*` 与 credentials 的组合。
- `requires_restart` 热更新不覆盖进程内旧值。
- Redis reload 如果启用，只触发 reload，不直接携带值。
- `generated-secrets` 如果启用：说明按级别进入 `StartupNotes`、不记日志；环境变量覆盖不写回、并发启动只写一次、注释和格式保留、`0600`（含严格 umask）；存在缺失项需要写入时，只读文件、符号链接、FIFO 和（仅 Unix）硬链接被拒绝且文件不变；写入后目录 fsync 失败是错误；没有缺失项时，只读文件和符号链接照常启动；文件不存在时产品的真实模板能创建出可加载的配置，含所有密钥都来自环境变量的情况。
- 单次通知、首次连接或重连后的临时读取失败，在没有新通知时也能恢复；受控时间覆盖退避增长/上限、状态清除、连续通知合并、namespace/origin 过滤、重连协调、取消等待和取消正在执行的回调。

## 参考项目

- AsterYggdrasil：先接入 registry、结构验证和 default seed，保留同步 runtime snapshot，适合已有服务渐进迁移。
- AsterDrive：配置项更完整，适合后续对齐 schema、admin action 和多进程 reload 策略。
