# `aster_forge_auth`

本 crate 只负责产品无关的本地会话机制：JWT 签发与校验、typed claims、refresh 单次轮换协调和产品存储 port。

可选 `login-backoff` feature 提供按「标识符 + 来源 IP」计数的登录失败退避（`LoginBackoff`），只在该 feature 下依赖 `aster_forge_cache`。来源以 `IpAddr` 传入，客户端 IP 提取与可信代理仍归 `aster_forge_middleware::client_ip`；本 crate 只做来源归组（IPv6 /64、IPv4-mapped → IPv4）。什么算失败、调用顺序、429 渲染和开关由产品决定。

可选 `credentials` feature 提供 `CredentialVerifier`：所有本地密码路径的唯一入口，按「退避检查 → 产品 lookup → 密码验证（无账号时 dummy hash）→ 交还账号」的固定顺序执行，拒绝是不透明的 `CredentialRejection`。不要为某个产品路径绕开它或增加读取账号状态的回调。

可选 `mfa` feature 提供 TOTP 与恢复码原语（`aster_forge_auth::mfa`）。factor、恢复码与重放标记存在产品表里，通过 `TotpStepStore` / `RecoveryCodeStore` 两个原子条件更新接入；不要在这里加入注册/挑战 HTTP 流程或产品账号表。

产品负责账号状态、权限、Cookie/Authorization transport、数据库实体与事务、会话与 token 缓存、审计、密钥加载/轮换和 API 错误映射。不要在这里引入 SeaORM、Actix、`aster_forge_middleware`、产品实体或业务权限。

## 验证

```bash
cargo test -p aster_forge_auth
cargo test -p aster_forge_auth --all-targets
cargo test -p aster_forge_auth --doc
cargo clippy -p aster_forge_auth --all-targets -- -D warnings
cargo test -p aster_forge_auth --no-default-features --features rust-crypto,password --all-targets
cargo clippy -p aster_forge_auth --no-default-features --features rust-crypto,password --all-targets -- -D warnings
cargo test -p aster_forge_auth --features login-backoff --all-targets
cargo test -p aster_forge_auth --features credentials,mfa --all-targets
cargo test -p aster_forge_auth --features login-backoff-redis-tests --test login_backoff_redis
cargo clippy -p aster_forge_auth --features password,login-backoff --all-targets -- -D warnings
bash scripts/test-auth-features.sh
```

登录退避的计数依赖 `CacheBackend::increment` 的原子性（每个窗口 epoch 一个计数器 + 一个截止时间 key），不要退回 set-if-absent 槽位或令牌之类的模拟。登录退避测试用注入时钟（不 sleep），memory 与 Redis 跑同一套场景（`tests/login_backoff_support`）；并发测试用 barrier，顺序敏感的竞态用可控的缓存包装强制交错，不靠调度运气。

`aws-lc-rs`（默认）和 `rust-crypto` 必须恰好选择一个，零/双 feature 编译失败，不使用 `--all-features`。产品组合入口先调用一次 `initialize_jwt_crypto_provider()`；不得在请求路径隐式安装/覆盖上游进程 provider。算法由运行时 policy 显式选择，保持 HS256/384/512 和 key 长度绑定。进程级初始化测试使用独立子进程。

refresh store 必须证明 CAS 是跨实例事实源；`RefreshCoordinator` 由产品实例持有，包含有界请求预算、取消和回收，不能每次请求重建，也不能替代数据库 CAS。

`rotate_refresh` / `resolve_conflict` 必须在产品事务里重新校验账号/version/restriction 和 sid。reuse 分类、必要撤销和必要审计同事务提交，再返回 typed rejection；不要通过 `Err` 认证拒绝把已安排的撤销回滚。产品错误通过 associated `Error` 原样返回。

禁止为了兼容旧 JWT 增加禁用 issuer/audience/sid 的开关或双来源 claims。公开 API 的注释应说明错误、提交、取消及授权边界，缺少文档会触发 `missing_docs`。
