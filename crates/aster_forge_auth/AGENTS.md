# `aster_forge_auth`

本 crate 只负责产品无关的本地会话机制：JWT 校验与 typed claims，以及（`accounts`）Forge 自己的账号表和会话表：签发、每个请求的会话检查、refresh、吊销和设备列表都由内核完成。

`src/` 按领域分模块（#548），公开路径就是领域模块，每个条目只有一条路径：私有的 `shared`（id、`AuthError`、锁序见证、表名）由 crate 根 re-export（RFC 0004 规则 2，不要把它改成 `pub mod`），其余是公开的领域模块 `credentials`、`tokens`、`accounts`（账号表和 store，以及会话、pending sign-in 两张表的 entity：迁移归 accounts 这个 DB 领域）、`sessions`（会话、会话证明、pending sign-in）、`sign_in`（第一因子、`PendingSignIn`、第二因子步骤）、`mfa`、`verification`、`flows`。依赖只往下：flows → sign_in → {sessions, accounts, mfa, verification} → {credentials, tokens} → shared；同层只允许 sessions → accounts。sign-in 和会话的加锁方法写在 `sign_in/`、`sessions/` 里的 `impl AccountStore` 块中，不要搬回 `accounts/`；`hold`、`hold_signed_in` 留在 `accounts/store.rs`，签名只用账号类型。feature 跟领域走：没有默认 feature，`tokens`、`password`、`credentials`、`accounts`、`migrations`、`mfa`、`verification`、`flows`，测试用 `test-support`、`database-container-tests`、`login-backoff-redis-tests`。

`credentials` feature 提供按「标识符 + 来源 IP」计数的登录失败退避（`LoginBackoff`）。`aster_forge_cache` 只在两个 feature 下依赖：`credentials` 用于登录失败退避，`mfa` 用于二次验证预算（`SecondFactorBudget`）。来源以 `IpAddr` 传入，客户端 IP 提取与可信代理仍归 `aster_forge_middleware::client_ip`；本 crate 只做来源归组（IPv6 /64、IPv4-mapped → IPv4）。什么算失败、调用顺序、429 渲染和开关由产品决定。

可选 `credentials` feature 提供 `CredentialVerifier`：所有本地密码路径的唯一入口，按「用 verifier 的 `IdentifierParser` 解析标识符（`UsernamePolicy` → `LoginIdentifier`，产品解析器 → 原样匹配的 `ExactIdentifier`，#379） → 退避检查 → 产品 lookup → 一个哈希许可内的密码验证（无账号或 hash 不可用时验 dummy）→ 交还账号」的固定顺序执行，拒绝是不透明的 `CredentialRejection`。不要为某个产品路径绕开它、增加读取账号状态的回调、让任何路径排队两次，或用 `#[error(transparent)]` 把驱动消息转进 `Display`。

`AccountId` 是账号表的 id，只在服务端使用；`AccountPublicId`（UUID v4）是账号的公开身份，也是唯一的 JWT subject。不要给 JWT subject 加字符串或整数构造入口、`AccountId` 与 `AccountPublicId` 之间的转换，或接受非规范形式的解析。`AuthTxn<'t, Stage>`（`accounts`）见证全局锁序 account → flow → mfa → cooldown → token → identity。见证只从 `aster_forge_db` 的事务边界在连接上刚开的事务（`Fresh<'_, DatabaseConnection>`）打开，入口是 `AuthConnection`（`TransactionSource`，#477）：`with_transaction`、`with_transaction_effects` 和它们的 retry 形式都接收它，不要另写 auth 专用的边界函数；借用回调的事务，构造函数 crate 私有；`transaction()` 只借出 `&aster_forge_db::transaction::TransactionRef`（`ConnectionTrait` + `InTransaction`，可传给其他领域的 `_in` 方法）。不要加公开构造入口、接收产品事务（包括 savepoint）的入口、`Clone`/`Copy`、回退的阶段转换、交出原始 `DatabaseTransaction` 或事务控制（begin/commit/rollback）的方法，也不要为见证另写一个事务边界。见证只约束 Forge 的 store，产品经 `transaction()` 的自有 SQL 自己守锁序。新的 store 方法要求自己那一阶段的 `AuthTxn`（需要账号的还要 `AccountHeld`），只往后 `advance`。 只有 `AccountStore` 的锁能进入 `stage::Account`（`AuthTxn::account_locked` 是 `pub(crate)`，只在锁住账号行之后调用）：不要把它重新公开，也不要为测试加公开入口，测试经 `AccountStore` 锁真实的账号（`tests/account_support`）。引用账号的表（MFA、外部身份）对 `ACCOUNTS_TABLE` 的 `id` 建 `ON DELETE RESTRICT` 外键，集合 `requires(ACCOUNTS_DOMAIN)`；新的此类表照做。管理员写入只经 `lock_for_admin`（按 id 升序锁操作者和目标，先判断操作者），清理已删除账号只经 `lock_deleted`，不要加绕过它们的锁。

写多行一律用 `aster_forge_db::lock::KeyOrdered`（#543）：先不加锁读出主键，排序后逐个按完整主键写（清理用 `skip_locked()`），锁下要再比的条件（过期时间、状态、fence）写进 `recheck`。不要写 `delete_many()` / `update_many()`、`Delete::many` / `Update::many` 或 `Query::delete` / `update`：clippy 的 `disallowed_methods` 会拦下（`clippy.toml` 里的 Forge 本地条目）。按完整主键、在调用方已持有的锁下只写一行的，每个 store 收进一个具名 helper，加 `#[expect(clippy::disallowed_methods, reason = "…")]` 写明原因；尚未改写的带 `reason = "pending #543 PR2: …"`，改写时同一个 PR 里删掉那个 `expect`，不要新增 pending。

可选 `accounts` feature 拥有 `aster_forge_auth_accounts`（domain `com.astercosm.forge.auth.accounts`，`accounts::migrations()` 需要 `migrations`）。entity 只在 `accounts/rows.rs` 里可见，所有查找和锁都从 `live()`（`deleted_at IS NULL`）开始；写入要么作用于已锁住的存活行（`set_session_version`），要么自己带 `deleted_at IS NULL` 条件（`replace_hash`）。`insert` 被拒后的用户名、地址检查（`taken_key`）是仅有的不经 `live()` 的读，不要在别处直接读表，也不要加不过 `live()` 的公开读。锁（`lock`、`lock_first_factor`、`lock_session`）和 `create` 只接受 `AuthTxn<'_, Open, NoAccount>`，锁是事务里的第一条语句，时钟在锁（或插入）之后读，判断只用锁下读到的行；`Held` 只由 store 构造。`create` 不先读（`insert_locked`），不要改成先查再插；名字和地址都没被占时是生成的键被占（PostgreSQL 落后的序列或公开 id），换新键重试一次，之后是可重试的 `GeneratedKeyTaken`。`lock_session` 只有一个，接受密封的 `SessionKind`（三种证明），不要为某种证明另加加锁方法。`rehash` 是一条带旧 hash 条件的更新，不要改成先读后写。`SessionProof` 只来自无 restriction 的访问 token，登录时间是产品 session 行的创建时间而不是 `iat`；不要给证明类型加公开构造入口或从 `FirstFactor` 转换。列表只有 keyset 分页（47 定，2026-12-09），不要加 offset 窗口；`AccountScope` 只能变成 `id IN (子查询)`，不要给它加别的拼接方式；`restrict` 和 `page_in` 都从 `live()` 的条件出发，已删除账号只经 `page_deleted_in` 和 `labels_in`。计数只有 `count_in`，不要给 `page_in` 加总数或开关。列表遇到读不出的行放进 `unreadable` 并只记 id 和列名，不要让一行坏数据挡住整个列表，也不要在日志里写值；单个读取仍然报 `CorruptRow`。账号导入（`accounts::import`）在旧表还有 `password_hash` 时每次都清空账号表再整张拷贝，这是“旧表是事实”的保证，不要改成增量或 upsert；所有拒绝在写入之前一次列出，不要在拷贝中途跳过或修正行；`Display`、`Debug` 和日志不写地址；命令行语法属于产品，Forge 只给 `AccountFix` 等结构化数据。重整（`reshape`）每一步都按目录判断、可重跑，不要改成按迁移记录判断；SQLite 上从不切换 `foreign_keys`（打开时拒绝），MySQL 上关掉的 `foreign_key_checks` 在同一个固定连接上无论成败都要打开回去。`UsernamePolicy` 拒绝 `~` 和超过 64 个字符是这张表的契约（`~<id>` 留给释放的名字），不要放宽。`any_ever_in` 只读 `aster_forge_auth_first_account` 的那一行（第一个账号的 `create` 或导入在同一个事务里写，永不删除），不要改回数账号行：从未激活的账号会被物理删除。注册保留的名字只有一种释放方式：`AccountFlows::delete_unactivated` 按 `(held_until, username)` 顺序逐个释放过期保留，账号从未激活时在同一个事务里删除账号；待激活账号的窗口截止和它名字的保留必须是同一个值（都来自认领时间），不要加单独删除过期保留的入口，也不要按账号 id 另起一趟删除，否则地址空闲和被占用的注册会在不同时间释放名字。释放时锁保留用 `SKIP LOCKED`，锁账号必须等待：跳过的话账号主人可以靠持有账号锁让名字晚一轮释放，又成了 oracle；激活、投递和管理员都不碰保留，所以"保留→账号"不会成环。窗口已过的激活邮件投递在锁账号之前就拒绝（`window_ended_unlocked`），不要删掉这个预检。`m20261210_000002_first_account` 在已有账号行的库上补写那一行，不要去掉补写。

可选 `mfa` feature 拥有 `aster_forge_auth_totp_factors` 和 `aster_forge_auth_recovery_codes`（domain `com.astercosm.forge.auth.mfa`，`mfa::migrations()` 需要 `migrations`）。迁移条目一经发布即冻结，schema 变化是 entity 变化加一个新条目。验证一律先扣 `SecondFactorBudget`，再加锁、再读时钟（`Clock::now(&见证)`；需要时间但没有因子行的写入先 ensure 一行空因子行，恢复码按自己那一行的锁读时钟）、再用一条条件更新消费（步数单调且绑定锁下读到的 secret、两步同码记较晚一步、恢复码 `used_at IS NULL`、确认绑定读到的待确认 secret）。加锁后读取因子（secret、待确认 secret）来校验码是正常流程；禁止的是读出消费状态后做无条件写入，消费只能是那一条带条件的更新。不要在扣预算前碰 store、不要让 `Display` 带 secret 或码，也不要为窗口外的同码碰撞加"往后延伸"之类的逻辑（已接受的残余风险）。secret 封装 context 和恢复码哈希前缀是持久化契约，改了就读不了已有数据。暂停点 `mfa_totp.verify.matched`（匹配码之后、条件更新之前）被 `tests/mfa.rs` 的 `the_spent_step_is_bound_to_the_secret_read` 使用，改名要一起改。

可选 `verification` feature 拥有 `aster_forge_auth_verification_tokens`（domain `com.astercosm.forge.auth`，`verification::migrations()` 需要 `migrations`）。每个（用途, 主体）一行，再次签发即覆盖；只存 secret 的哈希（链接 SHA-256、验证码带 key 的 HMAC）；每次签发换 `IssueId` 围栏。写入先 ensure-and-lock / 锁行，再读 store 的时钟（`aster_forge_db::clock::Clock`，#286：构造时从 `ForgeReady` 得到，只能凭锁见证读，方法不再接收时钟参数）；未知、过期、已用、被覆盖、被围栏、次数用尽一律 `None` / `Rejected`，不要加区分它们的返回值。账号主体只从持有账号的见证构造，方法里还要核对见证持有的账号。暂停点 `verification_tokens.locked` 和 `verification_cleanup.expired_selected`（共用的 `delete_fenced`，按 select 读到的 fence 删除，不按时间）被 `tests/verification.rs` 的交错测试使用，改名要一起改。release schema 快照由 `tests/verification.rs`（同时启用 `accounts` 和 `mfa`）对本 crate 所有集合一起检查，新领域的集合要加进去。

同一 feature 还拥有 `aster_forge_auth_verification_cooldowns`（同一 domain 的第二个条目），存发送额度的名额：每个窗口（`AllowanceWindow`，`count` 次每 `period`）的每个名额一行，主键 `(subject_digest, purpose, period_secs, slot)`，窗口按周期命名，周期相同的窗口跨 `Allowance` 共用名额。`CooldownStore::try_take_in` 是唯一的占用入口，多窗口、多主体全有或全无：按 (digest, 周期, 编号) 排序逐行 ensure-and-lock（每行在自己的锁下读出，`aster_forge_db::lock::ensure_locked`），最后一个锁之后才读时钟；拒绝不挪动任何名额（不延长、不部分占用）。`clear_in` 删一个用途下这些主体的名额（用过链接或换地址时）。表里只存编码后主体在 `CooldownKey`（标签 `aster-forge/verification-cooldown/v1`）下的 HMAC，不存地址或无 key 哈希；编码（`address:`、token 主体原样、pair 为 `<主体>|address:<地址>`）和标签是持久化契约，改了会让已占用的名额全部失效。不要为额度加 GCRA/缓存路径、单窗口或单主体的第二个入口或区分"为什么用完"的返回值。排序只覆盖一次调用：文档和注释不要声称跨调用也不会死锁，也不要把 `try_take_in` 改成消耗见证、一个事务只能调一次（邮箱变更要在同一事务里先对账号、再对新地址做两次不同回答的决定）；跨调用的规则是每个事务按同一顺序调用，`tests/cooldown.rs` 钉住了同序排队和反序死锁两种情况。`delete_expired`（`cooldown/upkeep.rs`）和 `clear_in` 都先不加锁读出行，再按主键顺序逐个按完整主键锁（清理用 `SKIP LOCKED`，`clear_in` 等待），最后逐行按完整主键删：不要改回一条 `DELETE … IN/OR` 或范围的 `FOR UPDATE`（锁的顺序由执行计划决定，会和按主键顺序加锁的占用死锁；MySQL 在小表上整表扫描，会锁住别的主体的行）。清理的 fence 是选中时读到的 `available_at`，删之前在锁下再比一次，不要退回只用 `available_at <= now`（时钟偏差超过周期时会删掉刚被占用的名额）。token 表仍用共用的 `delete_fenced`。暂停点 `verification_cooldowns.locked`（每锁一行触发一次）、`verification_cooldowns.clear_read` 和 `verification_cleanup.expired_selected` 被 `tests/cooldown.rs` 的交错测试使用，改名要一起改。

产品负责账号状态、权限、Cookie/Authorization transport、产品自己的数据库实体与事务边界、会话与 token 缓存、审计、密钥加载/轮换和 API 错误映射。不要在这里引入 Actix、`aster_forge_middleware`、产品实体或业务权限。SeaORM 只在 `accounts` / `migrations` 后面使用，范围限于锁序见证 `AuthTxn`、Forge 自有的 auth 表（实体 crate-private，经 `ForgeStore` 暴露）和账号导入对产品表的一次性读取与重整（`accounts::import`，只经产品 migration 的 `SchemaManager`，按产品给的名称）；JWT、密码、退避和 credentials 的代码不得依赖它。

审查和改动以 crate 文档页的“威胁模型”一节为边界：只修对应到“防”的行；新的探测途径先开 issue，加行由 47 拍板；改了机制要同步更新对应的行。

## 验证

```bash
cargo test -p aster_forge_auth --no-default-features --features tokens --all-targets
cargo test -p aster_forge_auth --no-default-features --features tokens,credentials --all-targets
cargo clippy -p aster_forge_auth --no-default-features --features tokens,credentials --all-targets -- -D warnings
cargo test -p aster_forge_auth --no-default-features --features credentials --all-targets
cargo test -p aster_forge_auth --features login-backoff-redis-tests --test login_backoff_redis
cargo test -p aster_forge_auth --no-default-features --features accounts,migrations,test-support --lib --test accounts --test sessions --test txn
cargo test -p aster_forge_auth --no-default-features --features accounts,migrations --doc
cargo test -p aster_forge_auth --no-default-features --features mfa,migrations --lib --test mfa
cargo test -p aster_forge_auth --no-default-features --features mfa,verification,migrations,test-support --lib --test verification --test cooldown --test decision_events --test account_import
cargo test -p aster_forge_auth --no-default-features --features flows,migrations,test-support --lib --test flows
cargo test -p aster_forge_auth --no-default-features --features database-container-tests --lib --test accounts --test sessions --test mfa --test verification --test cooldown --test account_import --test flows
cargo clippy -p aster_forge_auth --all-targets --all-features -- -D warnings
bash scripts/test-auth-features.sh
```

产品的 TOTP 因子只经 `mfa::TotpImport` 导入：先判定全部记录、有拒绝就什么都不写，再一个事务写入；不要加回逐账号的公开导入入口（`adopt_totp_secret_in` 已删除，写入步骤 `store/adopt.rs` 是 crate 私有的），也不要让拒绝、错误或日志带 secret（`TotpImportSecret` 没有显示值的 `Debug`）。导入不删产品的表。

登录退避的计数依赖 `CacheBackend::increment` 的原子性（每个窗口 epoch 一个计数器 + 一个截止时间 key），不要退回 set-if-absent 槽位或令牌之类的模拟。登录退避测试用注入时钟（不 sleep），memory 与 Redis 跑同一套场景（`tests/login_backoff_support`）；并发测试用 barrier，顺序敏感的竞态用可控的缓存包装强制交错，不靠调度运气。

JWT 校验（`tokens` 模块）由 `tokens` feature 启用，不带数据库；签发只在 `accounts` 下，由会话 store 调用：`SessionTokens::new(verifier)` 用 verifier 的 key 和 domain 建 crate 私有的签名器（随机 id 来源也是 crate 私有的），不要再公开签名器或可注入的 id 来源。`password`、`credentials` 不带 `tokens` 时可独立使用，依赖图中没有 HMAC。JWT 由 `aster_forge_crypto` 的 RustCrypto HMAC 签名和验签，算法由 `JwtDomain` 选择，保留 HS256/384/512 和各自的密钥长度下限。JWT 公共接口和既有签发格式由固定向量锁定。

refresh 在会话行上轮换（先锁账号再锁行），刚被换掉的 refresh id 在 `REFRESH_REUSE_GRACE` 内返回同一对，之后只吊销这个会话；不要恢复进程内协调器或按账号全部吊销。宽限窗口的年龄是墙钟差，为负（本实例时钟落后于轮换的实例、时钟回拨）时饱和为零、算在窗口内，不要加回 `age >= 0` 的下限。

会话清理（`Sessions::delete_expired`）先不加锁读候选，再在事务里 `SKIP LOCKED` 逐个按主键锁候选所属的账号（不要改成 `IN` 列表：小表上 MySQL 可能整表扫描、锁住所有账号），再读一次哪些候选还在，只按主键删这些，删除时再判断一次已结束。它和其他路径一样先账号后会话行，从不等待，也不锁活着的行或范围（MySQL 的锁定范围扫描会挡住别的账号的 refresh 和登录）。不要改回对会话表直接 `FOR UPDATE SKIP LOCKED` 的范围扫描，也不要去掉删除时的再判断（清理实例时钟走快时，会删掉另一个实例刚刷新的会话）。暂停点 `sessions_cleanup.selected`、`sessions_cleanup.deleted`（会话表）和 `pending_cleanup.selected`、`pending_cleanup.deleted`（pending 表）各自独立，暂停点一旦 arm 会一直生效，不要两张表共用一个名字；前两个被 `tests/accounts/sessions.rs` 使用，改名要一起改。产品按 `sid` 存附加信息的表，外键必须 `ON DELETE CASCADE`：`Sessions::connect` 启动时查目录，不是就拒绝启动；不要把它改回产品自己调的测试辅助函数，也不要加回同步的 `connect`。

bearer 会话（启动器）和浏览器会话在同一张表里，用 `kind` 区分：不要另建 bearer 凭据表，也不要让 bearer 行满足 `lock_session`、recency 或 reverify（`live_row` 只认浏览器行），不要给 `bearer()` 加缓存。轮换和 invalidate 先不加锁按 hash 读行，确认属于锁住的账号后才按主键锁行再检查（不要改回按 hash 直接 `FOR UPDATE`：那会在没有那个账号的锁时锁住别的账号的行），同一个 token 只能轮换一次。必须改密码的账号拿不到 bearer 会话。两种行的列由 CHECK 约束 `ck_aster_forge_auth_sessions_kind` 分开，改列时一起改约束和 `rows/tests.rs` 里的声明。

两次请求之间的登录只存在 `aster_forge_auth_pending_sign_ins` 里：不要加回产品记录第一因子的入口（`from_mfa_flow`）或产品自己的 flow 表，也不要给这张表加产品列（回跳路径、地址等放产品按 id 的附加信息表）。`Sessions::find_pending` 在事务之外按 hash 查行，`continue_sign_in(auth, &lookup)` 在事务里第一条语句就锁账号，再按主键锁行再检查（不要把查找挪回事务里：MySQL 上第一次普通读会在等账号锁之前固定快照）；完成时删行，不留 consumed 标记；尝试次数只由账号的 `SecondFactorBudget` 限制。

`SessionTokens::new` 在启动时用一对探针 token 做签发再验证的往返，签发器和验证器的 domain 或 key 不一致就拒绝启动（`SessionTokensError`）；不要把它改回不检查的构造函数。`revoke_others_in`、`sign_out_in` 只接受 `HeldSession`（账号锁和它的活会话是一个值），不要加回分别传锁和会话的签名。

会话证明只能从 `Sessions::live` 的结果造出来；不要加回从 token 和账号直接造证明的构造函数，也不要给产品签 token 的公开入口。

产品配置里的时长和数量一律是 `aster_forge_utils::setting::Bounded<B>`（#475，#478 起与产品的有界设置同一个类型）：新设置在 `setting.rs` 加一个标记类型（`Bounds` 的范围和 `NAME`、越界常量的 compile_fail doctest、`setting/tests.rs` 里的范围断言），不要让公开 API 接收裸秒数或裸数量、加 `from_secs(u32) -> Result` 之类的第二个运行期入口，或用声明宏生成 newtype。签发时长只随每次签发传入（`TokenLifetimes`），不要放回 `JwtDomain`。

禁止为了兼容旧 JWT 增加禁用 issuer/audience/sid 的开关或双来源 claims。公开 API 的注释应说明错误、提交、取消及授权边界，缺少文档会触发 `missing_docs`。

`account-flows`（`src/flows/`）：请求路径（`request_password_reset`、`request_activation`）不能变成 `async`，也不能碰任何 store；查账号、锁、额度、链接、邮件、审计全在 worker 的一个事务里。不要给 `AccountHooks` 的方法加默认实现，也不要给 `MailFlow` 加 `#[non_exhaustive]`。`FlowStores` 只能由 `FlowStores::connect` 从一个 `ForgeReady` 得到（审计 store 用产品传入的那个的 handles 在同一个 `ready` 上重连，缺表在 connect 时拒绝），不要加接受单独 `DatabaseConnection` 的构造函数。`DeferredMailWorker::run` 在调用时（不是第一次 poll 时）开始接受请求；worker 不在时的 ERROR 和队列满时的 WARN 都是每段一次，不要改成每个请求一条。

