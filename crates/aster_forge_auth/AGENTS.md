# `aster_forge_auth`

本 crate 只负责产品无关的本地会话机制：JWT 签发与校验、typed claims、refresh 单次轮换协调和产品存储 port。

可选 `login-backoff` feature 提供按「标识符 + 来源 IP」计数的登录失败退避（`LoginBackoff`），只在该 feature 下依赖 `aster_forge_cache`。来源以 `IpAddr` 传入，客户端 IP 提取与可信代理仍归 `aster_forge_middleware::client_ip`；本 crate 只做来源归组（IPv6 /64、IPv4-mapped → IPv4）。什么算失败、调用顺序、429 渲染和开关由产品决定。

可选 `credentials` feature 提供 `CredentialVerifier`：所有本地密码路径的唯一入口，按「解析标识符 → 退避检查 → 产品 lookup → 一个哈希许可内的密码验证（无账号或 hash 不可用时验 dummy）→ 交还账号」的固定顺序执行，拒绝是不透明的 `CredentialRejection`。不要为某个产品路径绕开它、增加读取账号状态的回调、让任何路径排队两次，或用 `#[error(transparent)]` 把驱动消息转进 `Display`。

`AccountId` 是产品的账号 id，只在服务端使用；`AccountPublicId`（UUID v4，存在产品的列里）是账号的公开身份，也是唯一的 JWT subject。不要给 JWT subject 加字符串或整数构造入口、`AccountId` 与 `AccountPublicId` 之间的转换，或接受非规范形式的解析。`AuthTxn<'t, Stage>`（`store`）见证全局锁序 account → flow → mfa → cooldown → token → identity。见证只由 `with_auth_transaction`（建在 `aster_forge_db::transaction::with_transaction` 上）产生，借用回调的事务，构造函数 crate 私有；`transaction()` 只借出 `&aster_forge_db::transaction::TransactionRef`（`ConnectionTrait` + `InTransaction`，可传给其他领域的 `_in` 方法）。不要加公开构造入口、接收产品事务（包括 savepoint）的入口、`Clone`/`Copy`、回退的阶段转换、交出原始 `DatabaseTransaction` 或事务控制（begin/commit/rollback）的方法，也不要为见证另写一个事务边界。见证只约束 Forge 的 store，产品经 `transaction()` 的自有 SQL 自己守锁序。新的 store 方法要求自己那一阶段的 `AuthTxn`（需要账号的还要 `AccountHeld`），只往后 `advance`。

产品负责账号状态、权限、Cookie/Authorization transport、产品自己的数据库实体与事务边界、会话与 token 缓存、审计、密钥加载/轮换和 API 错误映射。不要在这里引入 Actix、`aster_forge_middleware`、产品实体或业务权限。SeaORM 只在 `store` 后面使用，范围限于锁序见证 `AuthTxn` 和之后 Forge 自有的 auth 表（实体 crate-private，经 `ForgeStore` 暴露）；JWT、密码、退避和 credentials 的代码不得依赖它。

## 验证

```bash
cargo test -p aster_forge_auth
cargo test -p aster_forge_auth --all-targets
cargo test -p aster_forge_auth --doc
cargo clippy -p aster_forge_auth --all-targets -- -D warnings
cargo test -p aster_forge_auth --no-default-features --features jwt,credentials --all-targets
cargo clippy -p aster_forge_auth --no-default-features --features jwt,credentials --all-targets -- -D warnings
cargo test -p aster_forge_auth --features login-backoff --all-targets
cargo test -p aster_forge_auth --features login-backoff-redis-tests --test login_backoff_redis
cargo clippy -p aster_forge_auth --features password,login-backoff --all-targets -- -D warnings
cargo test -p aster_forge_auth --no-default-features --features password,login-backoff,credentials --all-targets
cargo test -p aster_forge_auth --no-default-features --features store --lib --test account
cargo test -p aster_forge_auth --no-default-features --features store --doc
bash scripts/test-auth-features.sh
```

登录退避的计数依赖 `CacheBackend::increment` 的原子性（每个窗口 epoch 一个计数器 + 一个截止时间 key），不要退回 set-if-absent 槽位或令牌之类的模拟。登录退避测试用注入时钟（不 sleep），memory 与 Redis 跑同一套场景（`tests/login_backoff_support`）；并发测试用 barrier，顺序敏感的竞态用可控的缓存包装强制交错，不靠调度运气。

JWT 相关模块（jwt、ids、refresh、coordinator）由默认 `jwt` feature 启用。关闭默认 feature 后，密码验证、退避和 credentials 可独立使用，依赖图中没有 HMAC。JWT 由 `aster_forge_crypto` 的 RustCrypto HMAC 签名和验签，算法由 `JwtPolicy` 选择，保留 HS256/384/512 和各自的密钥长度下限。JWT 公共接口和既有签发格式由固定向量锁定。

refresh store 必须证明 CAS 是跨实例事实源；`RefreshCoordinator` 由产品实例持有，包含有界请求预算、取消和回收，不能每次请求重建，也不能替代数据库 CAS。

`rotate_refresh` / `resolve_conflict` 必须在产品事务里重新校验账号/version/restriction 和 sid。reuse 分类、必要撤销和必要审计同事务提交，再返回 typed rejection；不要通过 `Err` 认证拒绝把已安排的撤销回滚。产品错误通过 associated `Error` 原样返回。

禁止为了兼容旧 JWT 增加禁用 issuer/audience/sid 的开关或双来源 claims。公开 API 的注释应说明错误、提交、取消及授权边界，缺少文档会触发 `missing_docs`。
