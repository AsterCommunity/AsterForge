# `aster_forge_auth`

本 crate 只负责产品无关的本地会话机制：JWT 签发与校验、typed claims、refresh 单次轮换协调和产品存储 port。

可选 `login-backoff` feature 提供按「标识符 + 来源 IP」计数的登录失败退避（`LoginBackoff`）。`aster_forge_cache` 只在两个 feature 下依赖：`login-backoff` 用于登录失败退避，`mfa` 用于二次验证预算（`SecondFactorBudget`）。来源以 `IpAddr` 传入，客户端 IP 提取与可信代理仍归 `aster_forge_middleware::client_ip`；本 crate 只做来源归组（IPv6 /64、IPv4-mapped → IPv4）。什么算失败、调用顺序、429 渲染和开关由产品决定。

可选 `credentials` feature 提供 `CredentialVerifier`：所有本地密码路径的唯一入口，按「解析标识符 → 退避检查 → 产品 lookup → 一个哈希许可内的密码验证（无账号或 hash 不可用时验 dummy）→ 交还账号」的固定顺序执行，拒绝是不透明的 `CredentialRejection`。不要为某个产品路径绕开它、增加读取账号状态的回调、让任何路径排队两次，或用 `#[error(transparent)]` 把驱动消息转进 `Display`。

`AccountId` 是产品的账号 id，只在服务端使用；`AccountPublicId`（UUID v4，存在产品的列里）是账号的公开身份，也是唯一的 JWT subject。不要给 JWT subject 加字符串或整数构造入口、`AccountId` 与 `AccountPublicId` 之间的转换，或接受非规范形式的解析。`AuthTxn<'t, Stage>`（`store`）见证全局锁序 account → flow → mfa → cooldown → token → identity。见证只由 `with_auth_transaction`（建在 `aster_forge_db::transaction::with_transaction` 上）产生，借用回调的事务，构造函数 crate 私有；`transaction()` 只借出 `&aster_forge_db::transaction::TransactionRef`（`ConnectionTrait` + `InTransaction`，可传给其他领域的 `_in` 方法）。不要加公开构造入口、接收产品事务（包括 savepoint）的入口、`Clone`/`Copy`、回退的阶段转换、交出原始 `DatabaseTransaction` 或事务控制（begin/commit/rollback）的方法，也不要为见证另写一个事务边界。见证只约束 Forge 的 store，产品经 `transaction()` 的自有 SQL 自己守锁序。新的 store 方法要求自己那一阶段的 `AuthTxn`（需要账号的还要 `AccountHeld`），只往后 `advance`。

可选 `mfa` feature 拥有 `aster_forge_auth_totp_factors` 和 `aster_forge_auth_recovery_codes`（domain `com.astercosm.forge.auth.mfa`，`mfa::migrations()` 需要 `migrations`）。迁移条目一经发布即冻结，schema 变化是 entity 变化加一个新条目。验证一律先扣 `SecondFactorBudget`，再加锁、再读时钟、再用一条条件更新消费（步数单调且绑定锁下读到的 secret、两步同码记较晚一步、恢复码 `used_at IS NULL`、确认绑定读到的待确认 secret）。加锁后读取因子（secret、待确认 secret）来校验码是正常流程；禁止的是读出消费状态后做无条件写入，消费只能是那一条带条件的更新。不要在扣预算前碰 store、不要让 `Display` 带 secret 或码，也不要为窗口外的同码碰撞加"往后延伸"之类的逻辑（已接受的残余风险）。secret 封装 context 和恢复码哈希前缀是持久化契约，改了就读不了已有数据。

可选 `verification` feature 拥有 `aster_forge_auth_verification_tokens`（domain `com.astercosm.forge.auth`，`verification::migrations()` 需要 `migrations`）。每个（用途, 主体）一行，再次签发即覆盖；只存 secret 的哈希（链接 SHA-256、验证码带 key 的 HMAC）；每次签发换 `IssueId` 围栏。写入先 ensure-and-lock / 锁行，再读按调用传入的时钟；未知、过期、已用、被覆盖、被围栏、次数用尽一律 `None` / `Rejected`，不要加区分它们的返回值。账号主体只从持有账号的见证构造，方法里还要核对见证持有的账号。暂停点 `verification_tokens.locked` 和 `verification_cleanup.expired_selected`（共用的 `delete_fenced`，按 select 读到的 fence 删除，不按时间）被 `tests/verification.rs` 的交错测试使用，改名要一起改。release schema 快照由 `tests/verification.rs`（同时启用 `mfa`）对本 crate 所有集合一起检查，新领域的集合要加进去。

同一 feature 还拥有 `aster_forge_auth_verification_cooldowns`（同一 domain 的第二个条目）。`CooldownStore::try_start_in` 是唯一的开始入口，多主体全有或全无：先按 digest 排序逐行 ensure-and-lock，再一次加锁读，最后才读时钟；拒绝不写任何冷却（不延长、不部分开始）。表里只存编码后主体在 `CooldownKey`（标签 `aster-forge/verification-cooldown/v1`）下的 HMAC，不存地址或无 key 哈希；编码（`address:`、token 主体原样）和标签是持久化契约，改了会让正在进行的冷却全部失效。不要为冷却加 GCRA/缓存路径、单主体的第二个入口或区分"为什么在冷却"的返回值。digest 排序只覆盖一次调用：文档和注释不要声称跨调用也不会死锁，也不要把 `try_start_in` 改成消耗见证、一个事务只能调一次（wave-3 的邮箱变更 E1 要在同一事务里先对账号、再对新地址做两次不同回答的决定）；跨调用的规则是每个事务按同一顺序调用，`tests/cooldown.rs` 钉住了同序排队和反序死锁两种情况。`delete_expired` 也走共用的 `delete_fenced`，fence 是选中时读到的 `available_at`，不要另写清理循环，也不要退回只用 `available_at <= now` 过滤（时钟偏差超过周期时会删掉刚重新开始的冷却）。暂停点 `verification_cooldowns.locked`（每锁一行触发一次）和 `verification_cleanup.expired_selected` 被 `tests/cooldown.rs` 的交错测试使用，改名要一起改。

产品负责账号状态、权限、Cookie/Authorization transport、产品自己的数据库实体与事务边界、会话与 token 缓存、审计、密钥加载/轮换和 API 错误映射。不要在这里引入 Actix、`aster_forge_middleware`、产品实体或业务权限。SeaORM 只在 `store` / `migrations` 后面使用，范围限于锁序见证 `AuthTxn` 和 Forge 自有的 auth 表（实体 crate-private，经 `ForgeStore` 暴露）；JWT、密码、退避和 credentials 的代码不得依赖它。

## 验证

```bash
cargo test -p aster_forge_auth
cargo test -p aster_forge_auth --all-targets
cargo test -p aster_forge_auth --doc
cargo clippy -p aster_forge_auth --all-targets -- -D warnings
cargo test -p aster_forge_auth --no-default-features --features rust-crypto,password --all-targets
cargo clippy -p aster_forge_auth --no-default-features --features rust-crypto,password --all-targets -- -D warnings
cargo test -p aster_forge_auth --features login-backoff --all-targets
cargo test -p aster_forge_auth --features login-backoff-redis-tests --test login_backoff_redis
cargo clippy -p aster_forge_auth --features password,login-backoff --all-targets -- -D warnings
cargo test -p aster_forge_auth --no-default-features --features password,login-backoff,credentials --all-targets
cargo test -p aster_forge_auth --no-default-features --features store --lib --test account
cargo test -p aster_forge_auth --no-default-features --features store --doc
cargo test -p aster_forge_auth --no-default-features --features mfa,migrations --lib --test mfa
cargo test -p aster_forge_auth --no-default-features --features mfa,verification,migrations --lib --test verification --test cooldown
cargo test -p aster_forge_auth --no-default-features --features database-container-tests --lib --test mfa --test verification --test cooldown
bash scripts/test-auth-features.sh
```

登录退避的计数依赖 `CacheBackend::increment` 的原子性（每个窗口 epoch 一个计数器 + 一个截止时间 key），不要退回 set-if-absent 槽位或令牌之类的模拟。登录退避测试用注入时钟（不 sleep），memory 与 Redis 跑同一套场景（`tests/login_backoff_support`）；并发测试用 barrier，顺序敏感的竞态用可控的缓存包装强制交错，不靠调度运气。

JWT 相关模块（jwt、ids、provider、refresh、coordinator）都在 `jwt` feature 下；`aws-lc-rs`（默认）和 `rust-crypto` 都启用 `jwt`。启用 `jwt` 时必须恰好选择一个后端，`jwt` 无后端或双后端编译失败，不使用 `--all-features`；不启用 `jwt` 的组合（`password`、`login-backoff`）合法且不引入 `jsonwebtoken`。新增的非 JWT 功能不能依赖 `jwt` 下的模块。JWT 加密实现不在运行时安装：jsonwebtoken 按编译进来的唯一后端自动选择，`provider.rs` 的 glob 导入探针在第二个后端被编进依赖图时让构建失败（E0659）。不要加回任何运行时安装、初始化标志或 `CryptoProvider*` 错误；探针依赖 jsonwebtoken 的 `crypto::aws_lc` / `crypto::rust_crypto` 模块名，升级 jsonwebtoken 时它们改名会在这里编译失败。算法由运行时 policy 显式选择，保持 HS256/384/512 和 key 长度绑定。进程级 provider 测试使用独立子进程。

refresh store 必须证明 CAS 是跨实例事实源；`RefreshCoordinator` 由产品实例持有，包含有界请求预算、取消和回收，不能每次请求重建，也不能替代数据库 CAS。

`rotate_refresh` / `resolve_conflict` 必须在产品事务里重新校验账号/version/restriction 和 sid。reuse 分类、必要撤销和必要审计同事务提交，再返回 typed rejection；不要通过 `Err` 认证拒绝把已安排的撤销回滚。产品错误通过 associated `Error` 原样返回。

禁止为了兼容旧 JWT 增加禁用 issuer/audience/sid 的开关或双来源 claims。公开 API 的注释应说明错误、提交、取消及授权边界，缺少文档会触发 `missing_docs`。
