# `aster_forge_auth`

本 crate 只负责产品无关的本地会话机制：JWT 签发与校验、typed claims、refresh 单次轮换协调和产品存储 port。

可选 `login-backoff` feature 提供按「标识符 + 来源 IP」计数的登录失败退避（`LoginBackoff`）。`aster_forge_cache` 只在两个 feature 下依赖：`login-backoff` 用于登录失败退避，`mfa` 用于二次验证预算（`SecondFactorBudget`）。来源以 `IpAddr` 传入，客户端 IP 提取与可信代理仍归 `aster_forge_middleware::client_ip`；本 crate 只做来源归组（IPv6 /64、IPv4-mapped → IPv4）。什么算失败、调用顺序、429 渲染和开关由产品决定。

可选 `credentials` feature 提供 `CredentialVerifier`：所有本地密码路径的唯一入口，按「用 verifier 的 `IdentifierParser` 解析标识符（`UsernamePolicy` → `LoginIdentifier`，产品解析器 → 原样匹配的 `ExactIdentifier`，#379） → 退避检查 → 产品 lookup → 一个哈希许可内的密码验证（无账号或 hash 不可用时验 dummy）→ 交还账号」的固定顺序执行，拒绝是不透明的 `CredentialRejection`。不要为某个产品路径绕开它、增加读取账号状态的回调、让任何路径排队两次，或用 `#[error(transparent)]` 把驱动消息转进 `Display`。

`AccountId` 是账号表的 id，只在服务端使用；`AccountPublicId`（UUID v4）是账号的公开身份，也是唯一的 JWT subject。不要给 JWT subject 加字符串或整数构造入口、`AccountId` 与 `AccountPublicId` 之间的转换，或接受非规范形式的解析。`AuthTxn<'t, Stage>`（`store`）见证全局锁序 account → flow → mfa → cooldown → token → identity。见证只从 `aster_forge_db` 的事务边界在连接上刚开的事务（`Fresh<'_, DatabaseConnection>`）打开，入口是 `AuthConnection`（`TransactionSource`，#477）：`with_transaction`、`with_effects` 和它们的 retry 形式都接收它，不要另写 auth 专用的边界函数；借用回调的事务，构造函数 crate 私有；`transaction()` 只借出 `&aster_forge_db::transaction::TransactionRef`（`ConnectionTrait` + `InTransaction`，可传给其他领域的 `_in` 方法）。不要加公开构造入口、接收产品事务（包括 savepoint）的入口、`Clone`/`Copy`、回退的阶段转换、交出原始 `DatabaseTransaction` 或事务控制（begin/commit/rollback）的方法，也不要为见证另写一个事务边界。见证只约束 Forge 的 store，产品经 `transaction()` 的自有 SQL 自己守锁序。新的 store 方法要求自己那一阶段的 `AuthTxn`（需要账号的还要 `AccountHeld`），只往后 `advance`。 只有 `AccountStore` 的锁能进入 `stage::Account`（`AuthTxn::account_locked` 是 `pub(crate)`，只在锁住账号行之后调用）：不要把它重新公开，也不要为测试加公开入口，测试经 `AccountStore` 锁真实的账号（`tests/account_support`）。引用账号的表（MFA、外部身份）对 `ACCOUNTS_TABLE` 的 `id` 建 `ON DELETE RESTRICT` 外键，集合 `requires(ACCOUNTS_DOMAIN)`；新的此类表照做。管理员写入只经 `lock_for_admin`（按 id 升序锁操作者和目标，先判断操作者），清理已删除账号只经 `lock_deleted`，不要加绕过它们的锁。

可选 `accounts` feature 拥有 `aster_forge_auth_accounts`（domain `com.astercosm.forge.auth.accounts`，`accounts::migrations()` 需要 `migrations`）。entity 只在 `accounts/rows.rs` 里可见，所有查找和锁都从 `live()`（`deleted_at IS NULL`）开始；写入要么作用于已锁住的存活行（`set_session_version`），要么自己带 `deleted_at IS NULL` 条件（`replace_hash`）。`any_ever` 和 `insert` 被拒后的用户名、地址检查（`taken_key`）是仅有的不经 `live()` 的读，不要在别处直接读表，也不要加不过 `live()` 的公开读。锁（`lock`、`lock_first_factor`、`lock_session`）和 `create` 只接受 `AuthTxn<'_, Open, NoAccount>`，锁是事务里的第一条语句，时钟在锁（或插入）之后读，判断只用锁下读到的行；`Held` 只由 store 构造。`create` 不先读（`insert_locked`），不要改成先查再插；名字和地址都没被占时是生成的键被占（PostgreSQL 落后的序列或公开 id），换新键重试一次，之后是可重试的 `GeneratedKeyTaken`。`lock_session` 只有一个，接受密封的 `SessionKind`（三种证明），不要为某种证明另加加锁方法。`rehash` 是一条带旧 hash 条件的更新，不要改成先读后写。`SessionProof` 只来自无 restriction 的访问 token，登录时间是产品 session 行的创建时间而不是 `iat`；不要给证明类型加公开构造入口或从 `FirstFactor` 转换。列表只有 keyset 分页（47 定，2026-12-09），不要加 offset 窗口；`AccountScope` 只能变成 `id IN (子查询)`，不要给它加别的拼接方式；`restrict` 和 `page_in` 都从 `live()` 的条件出发，已删除账号只经 `page_deleted_in` 和 `labels_in`。计数只有 `count_in`，不要给 `page_in` 加总数或开关。列表遇到读不出的行放进 `unreadable` 并只记 id 和列名，不要让一行坏数据挡住整个列表，也不要在日志里写值；单个读取仍然报 `CorruptRow`。账号导入（`accounts::import`）在旧表还有 `password_hash` 时每次都清空账号表再整张拷贝，这是“旧表是事实”的保证，不要改成增量或 upsert；所有拒绝在写入之前一次列出，不要在拷贝中途跳过或修正行；`Display`、`Debug` 和日志不写地址；命令行语法属于产品，Forge 只给 `AccountFix` 等结构化数据。重整（`reshape`）每一步都按目录判断、可重跑，不要改成按迁移记录判断；SQLite 上从不切换 `foreign_keys`（打开时拒绝），MySQL 上关掉的 `foreign_key_checks` 在同一个固定连接上无论成败都要打开回去。`UsernamePolicy` 拒绝 `~` 和超过 64 个字符是这张表的契约（`~<id>` 留给释放的名字），不要放宽。

可选 `mfa` feature 拥有 `aster_forge_auth_totp_factors` 和 `aster_forge_auth_recovery_codes`（domain `com.astercosm.forge.auth.mfa`，`mfa::migrations()` 需要 `migrations`）。迁移条目一经发布即冻结，schema 变化是 entity 变化加一个新条目。验证一律先扣 `SecondFactorBudget`，再加锁、再读时钟（`Clock::now(&见证)`；需要时间但没有因子行的写入先 ensure 一行空因子行，恢复码按自己那一行的锁读时钟）、再用一条条件更新消费（步数单调且绑定锁下读到的 secret、两步同码记较晚一步、恢复码 `used_at IS NULL`、确认绑定读到的待确认 secret）。加锁后读取因子（secret、待确认 secret）来校验码是正常流程；禁止的是读出消费状态后做无条件写入，消费只能是那一条带条件的更新。不要在扣预算前碰 store、不要让 `Display` 带 secret 或码，也不要为窗口外的同码碰撞加"往后延伸"之类的逻辑（已接受的残余风险）。secret 封装 context 和恢复码哈希前缀是持久化契约，改了就读不了已有数据。暂停点 `mfa_totp.verify.matched`（匹配码之后、条件更新之前）被 `tests/mfa.rs` 的 `the_spent_step_is_bound_to_the_secret_read` 使用，改名要一起改。

可选 `verification` feature 拥有 `aster_forge_auth_verification_tokens`（domain `com.astercosm.forge.auth`，`verification::migrations()` 需要 `migrations`）。每个（用途, 主体）一行，再次签发即覆盖；只存 secret 的哈希（链接 SHA-256、验证码带 key 的 HMAC）；每次签发换 `IssueId` 围栏。写入先 ensure-and-lock / 锁行，再读 store 的时钟（`aster_forge_db::clock::Clock`，#286：构造时从 `ForgeReady` 得到，只能凭锁见证读，方法不再接收时钟参数）；未知、过期、已用、被覆盖、被围栏、次数用尽一律 `None` / `Rejected`，不要加区分它们的返回值。账号主体只从持有账号的见证构造，方法里还要核对见证持有的账号。暂停点 `verification_tokens.locked` 和 `verification_cleanup.expired_selected`（共用的 `delete_fenced`，按 select 读到的 fence 删除，不按时间）被 `tests/verification.rs` 的交错测试使用，改名要一起改。release schema 快照由 `tests/verification.rs`（同时启用 `accounts` 和 `mfa`）对本 crate 所有集合一起检查，新领域的集合要加进去。

同一 feature 还拥有 `aster_forge_auth_verification_cooldowns`（同一 domain 的第二个条目）。`CooldownStore::try_start_in` 是唯一的开始入口，多主体全有或全无：先按 digest 排序逐行 ensure-and-lock（每行在自己的锁下读出，`aster_forge_db::lock::ensure_locked`），最后才读时钟；拒绝不写任何冷却（不延长、不部分开始）。表里只存编码后主体在 `CooldownKey`（标签 `aster-forge/verification-cooldown/v1`）下的 HMAC，不存地址或无 key 哈希；编码（`address:`、token 主体原样）和标签是持久化契约，改了会让正在进行的冷却全部失效。不要为冷却加 GCRA/缓存路径、单主体的第二个入口或区分"为什么在冷却"的返回值。digest 排序只覆盖一次调用：文档和注释不要声称跨调用也不会死锁，也不要把 `try_start_in` 改成消耗见证、一个事务只能调一次（wave-3 的邮箱变更 E1 要在同一事务里先对账号、再对新地址做两次不同回答的决定）；跨调用的规则是每个事务按同一顺序调用，`tests/cooldown.rs` 钉住了同序排队和反序死锁两种情况。`delete_expired` 也走共用的 `delete_fenced`，fence 是选中时读到的 `available_at`，不要另写清理循环，也不要退回只用 `available_at <= now` 过滤（时钟偏差超过周期时会删掉刚重新开始的冷却）。暂停点 `verification_cooldowns.locked`（每锁一行触发一次）和 `verification_cleanup.expired_selected` 被 `tests/cooldown.rs` 的交错测试使用，改名要一起改。

`migrations` feature 还提供 `migrations::CanonicalColumns`：产品在自己的 migration 里调用一次，把产品表里已存的用户名（`CanonicalForm::Username(policy)`，即 `UsernamePolicy::parse`）和邮箱（`CanonicalForm::Email`，即 `NormalizedEmail::parse`）改成规范形式。规范化只用这两个解析器，不要加 SQL `LOWER()`、自定义闭包或第二个近似入口（Drive 和 Ygg 的 username、email 都走这一个）。保存同一批值的表（Drive 的 `users` 与 `user_email_claims`）放在同一次调用的多个 `CanonicalTable` 里，不要拆成多次调用：否则 MySQL 上可能一张表已改、另一张被拒。顺序固定：catalog 先确认表、列存在，key 是单列主键或单列唯一索引（否则 `KeyNotUnique`），读出各列的字符容量；再全部读出并检查，有解析不了、规范形式放不下或 `unique` 列里共享规范值的行就全部列出、任何表都不改；MySQL 上检查通过后才把每张表的列在一条 `ALTER TABLE` 里改成 `utf8mb4_0900_bin`（经 `aster_forge_db_migration::ByteExactColumns`；DDL 无法回滚；同一 `FULLTEXT` 索引的列必须一起改；保留列的其余定义和索引，它改不了的列（不是 `utf8mb4` 字符串、在外键里、`FULLTEXT` 伙伴没声明）返回 `CanonicalColumnsError::ByteExact`，转成 `DbErr` 时原样传出它的表、列和原因或驱动错误），并且在改写之前；最后在挡住写入的事务里重新读、重新检查全部表、按 key 改写。事务里的检查在 MySQL 上拒绝时排序规则已改、行未改，`Refused` 的 `Display` 只说"没有行被改写"，不要改回"什么都没改"。`check` 是不改动任何东西的预检，和 `run` 共用同一段检查代码（`prepare` + `check_rows`），不要给它另写一份；唯一性只取自 `unique`/`column` 声明，不读 catalog 的索引。不要自动改名，不要把列出的值放进 `Display` 或 `Debug`（报告只经 `From<CanonicalColumnsError> for DbErr` 进 `DbErr::Migration`，最多 100 行，由 `operator_detail()` 给运维看）。暂停点 `canonical_columns.locked`（加锁读取全部表之后、改写之前）被 `tests/canonicalize/product.rs` 的 `writers_wait_for_the_rewrite` 使用，改名要一起改。

产品负责账号状态、权限、Cookie/Authorization transport、产品自己的数据库实体与事务边界、会话与 token 缓存、审计、密钥加载/轮换和 API 错误映射。不要在这里引入 Actix、`aster_forge_middleware`、产品实体或业务权限。SeaORM 只在 `store` / `migrations` 后面使用，范围限于锁序见证 `AuthTxn`、Forge 自有的 auth 表（实体 crate-private，经 `ForgeStore` 暴露）和 `migrations::CanonicalColumns` 对产品表的一次性改写（只经产品 migration 的 `SchemaManager`，按产品给的名称）；JWT、密码、退避和 credentials 的代码不得依赖它。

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
cargo test -p aster_forge_auth --no-default-features --features accounts,migrations --lib --test accounts
cargo test -p aster_forge_auth --no-default-features --features mfa,migrations --lib --test mfa
cargo test -p aster_forge_auth --no-default-features --features mfa,verification,migrations --lib --test verification --test cooldown
cargo test -p aster_forge_auth --no-default-features --features migrations --lib --test canonicalize
cargo test -p aster_forge_auth --no-default-features --features database-container-tests --lib --test accounts --test mfa --test verification --test cooldown --test canonicalize
bash scripts/test-auth-features.sh
```

登录退避的计数依赖 `CacheBackend::increment` 的原子性（每个窗口 epoch 一个计数器 + 一个截止时间 key），不要退回 set-if-absent 槽位或令牌之类的模拟。登录退避测试用注入时钟（不 sleep），memory 与 Redis 跑同一套场景（`tests/login_backoff_support`）；并发测试用 barrier，顺序敏感的竞态用可控的缓存包装强制交错，不靠调度运气。

JWT 相关模块（jwt、ids、refresh、coordinator）由默认 `jwt` feature 启用。关闭默认 feature 后，密码验证、退避和 credentials 可独立使用，依赖图中没有 HMAC。JWT 由 `aster_forge_crypto` 的 RustCrypto HMAC 签名和验签，算法由 `JwtDomain` 选择，保留 HS256/384/512 和各自的密钥长度下限。JWT 公共接口和既有签发格式由固定向量锁定。

refresh store 必须证明 CAS 是跨实例事实源；`RefreshCoordinator` 由产品实例持有，包含有界请求预算、取消和回收，不能每次请求重建，也不能替代数据库 CAS。

`rotate_refresh` / `resolve_conflict` 必须在产品事务里重新校验账号/version/restriction 和 sid。reuse 分类、必要撤销和必要审计同事务提交，再返回 typed rejection；不要通过 `Err` 认证拒绝把已安排的撤销回滚。产品错误通过 associated `Error` 原样返回。

产品配置里的时长和数量一律是 `aster_forge_utils::setting::Bounded<B>`（#475，#478 起与产品的有界设置同一个类型）：新设置在 `setting.rs` 加一个标记类型（`Bounds` 的范围和 `NAME`、越界常量的 compile_fail doctest、`setting/tests.rs` 里的范围断言），不要让公开 API 接收裸秒数或裸数量、加 `from_secs(u32) -> Result` 之类的第二个运行期入口，或用声明宏生成 newtype。签发时长只随每次签发传入（`TokenLifetimes`），不要放回 `JwtDomain`。

禁止为了兼容旧 JWT 增加禁用 issuer/audience/sid 的开关或双来源 claims。公开 API 的注释应说明错误、提交、取消及授权边界，缺少文档会触发 `missing_docs`。
