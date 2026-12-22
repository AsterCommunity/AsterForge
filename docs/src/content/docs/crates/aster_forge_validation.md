---
title: "aster_forge_validation"
---

> API 参考：[docs.rs/aster_forge_validation](https://docs.rs/aster_forge_validation)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_validation` 提供跨项目共享的输入校验。当前覆盖 display text、public asset URL、email、email policy list 和文件/文件夹名。

错误携带闭集类别 `kind()`、字段标签 `field()` 和日志安全的消息；`Display` 永远不包含被校验的输入，产品 API、service 和本地化层按结构化字段自行映射。

## 适用场景

- 邮箱格式校验和规范化。
- 提取邮箱域名。
- 邮箱 allowlist / blocklist 条目的规范化、排序去重和精确匹配。
- 运行时展示文本 trim、长度限制和控制字符处理。
- favicon、wordmark、provider icon 等公开前端资源 URL 的基础校验。
- 文件名 Unicode 规范化。
- 文件/文件夹名非法字符和保留名检查。
- copy name 生成。
- 同一作用域内不区分大小写和 Unicode 形式的唯一名称：名称键（feature `name-key`）。
- blob key 到存储路径转换。
- UTF-8 安全截断。

不适合放在这里的内容：

- 产品用户名规则。
- 密码策略。
- 产品 branding 默认值、legacy 文案迁移和公开配置 visibility。
- 产品账号是否允许注册、是否启用 allowlist、命中 blocklist 后返回什么错误码。
- object storage key 安全。
- API 错误码和本地化。

## Cargo 接入

```toml
[dependencies]
aster_forge_validation = { git = "https://github.com/AsterCommunity/AsterForge" }
```

feature：

- `name-key`：`name_key` 模块（`NameKey`、`FoldedName`），以及 `NameKey` 作为 sea-orm 实体字段所需的 value trait 和 serde。哈希经由 `aster_forge_crypto`（`sha256`），折叠用 ICU4X（`icu_normalizer`、`icu_casemap` 及其数据 crate，全部精确钉在 `=2.4.0`）。`icu_normalizer` 及其数据不受 feature 控制：它是整个 crate 唯一的规范化实现，文件名和邮箱也用它（#513）。

## Display

模块：`display`

主要 API：

- `TextBounds`：一个文本设置的上限和名字，标记类型给出 `MAX_BYTES`（trim 后的字节数）和 `NAME`（错误的 `field`），和 `Bounded` 的 `Bounds` 一样。
- `DisplayText<B: TextBounds>`：展示文本设置（标题、描述）：trim 后检查最大长度、控制字符（Unicode 类别 Cc）和不可见格式字符（Unicode 类别 Cf，例如零宽空格、双向控制符）。空字符串是合法值（`is_empty()`），产品可以把它读成“用默认值”。
- `PublicAssetUrl<B: TextBounds>`：公开资源 URL 设置（favicon、wordmark）：trim、检查最大长度、拒绝空白字符、控制字符和格式字符，并要求值是以 `/` 开头的路径（含 `//host/...` 这样的协议相对 URL，它和绝对 URL 一样从那台主机加载；`/\host` 被拒绝，因为浏览器把 `\` 当作 `/`）或 `http(s)` 绝对 URL；空字符串合法。
- `is_public_asset_url(value)`：公开资源 URL predicate（同样拒绝 `/\`）。

两个类型都实现 `FromStr`（错误是 `ValidationError`，`field` 是 `B::NAME`，不含取值）和 `Display`（存储形式，就是原来的 normalizer 存的 trim 后文本）。产品把设置声明成 `aster_forge_config::system::ConfigKey<DisplayText<BrandingTitle>>` 等（#512，`SettingValue` 实现在 `aster_forge_config`）。内置默认值用 `DisplayText::from_static("Aster")` / `PublicAssetUrl::from_static("/favicon.svg")` 写成常量，借用 `&'static str` 不复制：只接受 `FromStr` 原样存下的文本（已 trim、不超长、无控制字符和格式字符；URL 无空白、控制字符和格式字符且是根相对路径或 http(s)，不含 `/\`），放在 `const` 项（或 `const { }` 块）里时不合规则编译不过；写在 `const fn` 里、运行时才调用的，要包一层 `const { }`，否则不合规则会在运行时 panic。`text` 模块是给别的 crate 用的 const 文本检查（`is_trimmed`、`is_blank`；crate 内另有 `has_whitespace`、`has_control`、`has_format_char`），和 `str::trim`、`char::is_whitespace`、`char::is_control` 的规则一致（逐个 Unicode 标量值测试过），格式字符表与 `unicode-properties` 的 `Cf` 类别逐标量值一致；`is_public_asset_url` 也是 `const fn`。原来的 `normalize_bounded_display_text`、`normalize_public_asset_url` 和宽松读取 `display_text_or_default`、`public_asset_url_or_default`、`strip_control_chars` 已删除：存储的值解析不了时按 #478 的规则拒绝启动，而不是悄悄换成默认值（#501）。

这些类型只处理可复用的字符串规则。产品侧仍然负责：

- 配置 key，例如 `branding_favicon_url`。
- 默认值，例如 `/favicon.svg` 或产品自己的 wordmark。
- 是否对匿名用户公开。
- HTML placeholder 名称和前端注入位置。
- 是否要迁移早期模板文案。

## Email

模块：`email`

主要 API：

- `NormalizedEmail::parse(input)`：地址唯一的规范形式。
- `validate_email(email)`：只检查已规范化的值的结构。
- `ascii_domain(domain)` / `NormalizedEmail::ascii_domain()`：域名的 IDNA ASCII（punycode）形式，用于和域名列表比较。
- `fold_like_email(text)`：`NormalizedEmail::parse` 对地址做的折叠（NFC 组合、ASCII 字母转小写、其他字母保持原样），给要和已存地址比较、但本身不是地址的文本用，例如搜索词。

`NormalizedEmail::parse` 在边界把地址解析一次，之后流程与端口只传这个类型；账号存储、查找、冷却、登录退避和归属判定都用它。规范在 [AsterForge#157](https://github.com/AsterCommunity/AsterForge/issues/157#issuecomment-7355275055) 冻结，测试按其中的示例表驱动。超过 `MAX_INPUT_BYTES`（2048 字节，#482）的输入不读内容，直接返回 `too_long`；这个上限限制的是写法，不是规范化后的值，依据见常量的文档。`UsernamePolicy::parse` / `derive`、`LoginIdentifier::parse`（`identifier` 字段）和 `ascii_domain` 用同一个上限。处理顺序：

1. 拒绝控制字符和不可见格式字符（Unicode Cf，例如零宽空格、双向控制符、软连字符）。在去空白之前检查，所以末尾带换行会被拒绝而不是去掉。
2. 去掉首尾空白。
3. NFC。
4. 只把 ASCII 字母转小写。本地部分的非 ASCII 字母保留大小写：`é@x.com` 与 `É@x.com` 是两个地址（域名在第 6 步按 UTS46 做大小写映射，`user@É.example` 与 `user@é.example` 是同一个地址）。ASCII 不区分大小写是对 RFC 5321 §2.4（本地部分区分大小写）的有意偏离，与业界做法和产品现有数据一致。
5. 再做一次 NFC：小写化可能让序列变得可合成（`J` + U+030C 没有预组合形式，`j` + U+030C 有）。
6. 在最后一个 `@` 处切分。本地部分含兼容字符（NFKC 形式不同，例如全角、连字、上标）时拒绝：RFC 6532 §3.1 规定不应做 NFKC，而保留它们会允许形近地址冒充。域名按 UTS46 映射（大小写、全角、punycode 写法归为同一个值），保存 Unicode 形式；punycode 解码后含格式字符（例如 ZWJ）的域名同样拒绝，保证规范化后的值再解析不变。
7. 用 `validate_email` 检查结构：254 字节上限按规范化后的值计算；域名不能有空标签（开头、结尾或连续的点），否则 `example.com.` 会绕过精确匹配的 `example.com` 策略条目，也会成为同一地址的第二种写法。

不做服务商特有的规则：保留 `+tag` 和 `.`。邮件发往规范化后的地址，也就是展示给用户的地址。规范化后的值再解析不变；`Debug` 脱敏；存放它的列必须按字节比较。

**持久化合约**：规范化后的地址是账号的存储键和唯一键，产生它的映射属于持久化合约。NFC 步骤走整个 crate 唯一的 `icu_normalizer`（版本钉死见「折叠版本」）；域名的 UTS 46 映射来自 `idna` crate。升级 `idna`（或它使用的 Unicode 数据）可能改变已有地址的规范化结果，因此属于持久化合约变更：采用前必须评估并迁移已存地址，不能当作一次悄悄的依赖升级。

产品侧仍然要决定：

- 是否允许某些域名。
- 邮箱是否必须唯一。
- 邮箱变更是否需要验证。

## Username 与登录标识符

用户名不区分大小写，机制在 Forge，策略在产品：

```rust
use aster_forge_validation::identity::login::LoginIdentifier;
use aster_forge_validation::identity::username::{Username, UsernamePolicy};

// 两个产品现行规则：4–16 个 ASCII 字母、数字、`-`、`_`。
const USERNAMES: UsernamePolicy = UsernamePolicy::ASCII_4_TO_16;
let username: Username = USERNAMES.parse(" Alice ")?; // 值为 "alice"
let identifier = LoginIdentifier::parse(input, &USERNAMES)?; // 含 @ 为邮箱，否则为用户名
```

- `Username` 只有一个值：去掉首尾空白、拒绝控制字符、按策略检查长度与字符、ASCII 小写化。存储、展示、查找、唯一约束与登录退避都用这个值，三种后端按字节比较：不折叠大小写，也不忽略尾随空格（MySQL 列为 `utf8mb4_0900_bin` 或 `VARBINARY`；`utf8mb4_bin` 忽略尾随空格，不满足）。产品按存储的小写形式展示用户名，这是预期行为。`Alice`、`ALICE`、`alice` 解析为同一个 `Username`。
- `UsernamePolicy::new(min, max, extra)` 是 `const fn`：额外字符只能是 ASCII 标点且不能含 `@`（保证与邮箱不歧义），非法策略在 `const` 中编译失败。策略只允许 ASCII，所以大小写折叠就是 ASCII 小写化。长度常量和 `min_len` / `max_len` 都按字节计；因为策略只允许 ASCII，字节等于字符（`MAX_USERNAME_LEN` 是 64 字节）。
- `derive(hint)` 从 provider 的首选用户名或邮箱本地部分推导候选（小写、保留允许字符、`.` 与空格换成第一个额外字符、截断到上限，不足下限为 `None`）；`with_suffix(base, suffix)` 生成冲突时的下一个候选。external sign-in 用它们生成用户名，产品不再各自复制长度逻辑。
- 错误是字段 `username` 的 `ValidationError`（`ControlChar`、`Empty`、`TooShort`、`TooLong`、`NonAscii`、`ForbiddenChar`），不包含输入。
- 已有用户名的产品接入时，用户名经账号导入（`aster_forge_auth::accounts::import::AccountImport`，见 [aster_forge_auth](/crates/aster_forge_auth/) 的「账号导入」）进入账号表：用产品的策略解析每个已存值，有解析不了或规范值冲突的行就在任何修改之前全部列出并拒绝（附一个没被占用的建议名字），不自动改名；通过之后存 `Username` 的值。

## Email Policy

模块：`email::policy`

主要 API：

- `EmailPolicyList`：也是 allowlist / blocklist 设置的类型（#512）：`FromStr` 读 JSON 字符串数组（空白条目忽略，其余条目都必须合法），`Display` 把 `entries()` 写成紧凑 JSON，和原来的产品 normalizer 存的一样。产品声明成 `aster_forge_config::system::ConfigKey<EmailPolicyList>`。
- `EmailPolicyList::from_items(items)`：严格解析条目。
- `EmailPolicyList::entries()`：规范化、去重、排序后的条目。
- `EmailPolicyList::matches(email, domain)`：检查规范化后的邮箱或域名是否精确命中。
- `parse_email_policy_item(item)`：把单条输入分类为 exact email 或 exact domain。
- `normalize_email_policy_email(email)`
- `normalize_email_policy_domain(domain)`
- `normalized_email_and_domain(email)`

条目规则：

- `alice@example.com` 表示精确邮箱。
- `example.com` 表示精确域名。
- `@example.com` 也表示精确域名。
- 空白条目会被忽略。
- 域名必须是 ASCII、包含点号，不能以点号开头/结尾，不能包含连续点号。
- 域名匹配是精确匹配，`example.com` 不会匹配 `sub.example.com`。

产品侧仍然负责：

- 配置 key 和默认值。
- allowlist 为空时是允许所有人还是拒绝所有人。
- allowlist / blocklist 的优先级。
- 命中策略后的 API 错误码和审计。

原来的 `normalize_email_policy_items` 和宽松读取 `from_items_lossy` 已删除（#512）：存储的列表有非法条目时按 #478 的规则拒绝启动，不再跳过。

```rust
aster_forge_config::define_config_registry! {
    pub static CONFIG_REGISTRY: ConfigRegistry<Product> = [Auth];
}
aster_forge_config::define_config_group! {
    pub group Auth: ConfigGroup<Product>;
    pub const AUTH_LOCAL_EMAIL_ALLOWLIST: EmailPolicyList =
        ("auth_local_email_allowlist", EmailPolicyList::default);
}
```

## Filename

模块：`filename`

主要 API：

- `normalize_name(name)`
- `normalize_validate_name(name)`
- `validate_name(name)`
- `storage_path_from_blob_key(blob_key)`
- `copy_name_template(name)`
- `format_copy_name(template, copy_number)`
- `format_copy_name_with_limit(template, copy_number, max_len)`
- `next_copy_name(name)`

文件名校验适合用户可见名称，不等同于对象存储 key 校验。存储 key 请用 `aster_forge_storage_core`。

`normalize_name` 做 NFC。整个 crate 只有一个 Unicode 规范化实现（#513）：文件名、邮箱地址和名称键的折叠都走同一个钉死版本的 ICU4X `icu_normalizer`（见下文“折叠版本”），所以三条路径不会因 Unicode 版本不同而结果不一致。`src/filename/tests.rs` 和 `tests/name_key.rs` 里的固定向量把它们锁在一起：分解形式的文件名规范化后与名称键认作同一名称的组合形式一致。文件名校验还拒绝不可见的 Unicode 格式字符（类别 Cf，含 U+202A–202E 与 U+2066–2069 双向控制符），错误类别是 `forbidden_char`，和邮箱解析一致；视觉伪装扩展名的字符不能进入名称。

## Copy name

`copy_name_template()` 和 `next_copy_name()` 用于复制文件时生成可读名称，例如：

- `report.pdf`
- `report (1).pdf`
- `report (2).pdf`

编号到 `u32::MAX` 耗尽时不会溢出，也不会回落到几乎必然已存在的 `(1)`：完整 stem 保留，
在其上开启新一层副本序列（`file (4294967295).txt` → `file (4294967295) (1).txt`），
一次性调用的产品侧也不会拿到一个大概率撞车的候选名。

括号里的编号按十进制 `u32` 解析，前导零会被规范化掉：`file (007).txt` 的下一名是 `file (8).txt`。不是十进制 `u32` 的后缀（例如 `file (7a)`、`file (-7)`）不当作副本编号，整个 stem 开启新的 `(1)` 层。

产品侧仍然负责在数据库里检查最终名称是否冲突。Forge 只生成候选名，不查询产品 repository。

## 名称键

模块：`name_key`（feature `name-key`，#474）

规则和 Finder、Explorer 一样：同一个文件夹（或产品定义的其他作用域）里的名称不区分大小写和 Unicode 形式地唯一，名称本身保留用户写的拼写。三种数据库上行为一致，不依赖任何数据库排序规则（collation）。

主要 API：

- `FoldedName::new(name)`：名称的折叠形式及其键。
- `FoldedName::key()`：`NameKey`，16 字节，写进键列、参与唯一索引。
- `FoldedName::matches(stored)`：确认按键查到的行确实是同一个名称。
- `NameKey::as_bytes()`；`NameKey` 实现 sea-orm 的 value trait（列类型 `Binary(16)`：MySQL `binary(16)`、PostgreSQL `bytea`、SQLite `blob(16)`）和 serde（32 个小写十六进制字符），读出或反序列化时不是恰好 16 字节就报错。产品不能自己构造键。
- `Debug` 两者都不打印内容（`FoldedName(..)`、`NameKey(..)`）：键是没有加盐的哈希，常见名称（玩家名、常见文件名）可以用字典反推，所以键要像名称本身一样对待，不写进日志。

产品实体都派生 `Serialize`、`Deserialize`（开 `openapi` 时还有 `ToSchema`），键列直接加进去，序列化后能原样读回；OpenAPI 里写成字符串：

```rust
/// `name` 的键：`FoldedName::new(&name).key()`。
#[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
pub name_key: NameKey,
```

响应里带上键，泄露的不会比旁边的名称更多。产品如果仍要用 `#[serde(skip_serializing)]` 把它挡在响应外，这个模型就读不回自己的输出（缺的字段没有 `Default` 可补），只能用在从不反序列化的模型上。

写入时存 `name` 和 `FoldedName::new(&name).key()`；按名称查找时先按键查，再用 `matches` 确认：

```rust
use aster_forge_validation::name_key::FoldedName;

let wanted = FoldedName::new(name);
let candidates = File::find()
    .filter(scope_condition)
    .filter(file::Column::NameKey.eq(wanted.key()))
    .all(db)
    .await?;
let hit = candidates.into_iter().find(|file| wanted.matches(&file.name));
```

### 折叠规则

折叠形式是 Unicode 的 canonical caseless match（Unicode 3.13，D145），再加一条照顾 Windows 的映射：

1. NFD。完全大小写折叠之前必须先分解：U+0345（希腊下写 iota）折叠成独立的 iota，会改变组合符号的顺序。
2. Unicode 完全大小写折叠（`CaseFolding.txt` 的 C 和 F，不用土耳其语的 T）：`ß`、`ẞ` 折叠为 `ss`，`ﬁ` 为 `fi`，词尾 `ς` 为 `σ`，`İ` 为 `i` 加 U+0307。
3. 无点 `ı`（U+0131）映射为 `i`。Windows（NTFS）把名称转成大写再比较，`ı` 的大写是 `I`，所以在 Windows 看来 `ı`、`i`、`I` 是同一个名称；Unicode 默认折叠不处理 `ı`，不加这一步就比 Windows 宽松。
4. NFC。折叠可能产生非规范化的结果：小写 `ΐ`（U+0390）折叠为 `ι` U+0308 U+0301，大写 `Ϊ́`（U+03AA U+0301）折叠为 `ϊ` U+0301，是同一段文本的不同形式。只做“先 NFC 再折叠”，两者的键就不同。

规范等价的名称（NFC 与 NFD、开尔文符号 `K` 与 `K`）键总是相同。原则是比客户端更严：`straße` 和 `strasse` 算同一个名称，Windows 不这样认为，所以产品可能拒绝某个客户端允许的组合。它不比 Windows（NTFS 逐字符转大写）或 macOS（规范分解加大小写折叠）更松，只有一个写明的例外：U+0345（希腊下写 iota）旁边还有别的组合符号时，大写映射会把它变成独立的大写 iota、改变组合符号的顺序，没有任何规则能同时跟上 Windows 和规范等价。例如 Windows 把 `α` U+0345 U+0301 和 `ΑΙ` U+0301 当成同一个名称，而它们的折叠形式分别是 `άι` 和 `αί`。兼容字符不合并（`Ａ` 不是 `A`），两个系统都是这样。

### 为什么是哈希列，不是 collation

- 三种数据库的 collation 能力不同：MySQL 的 `utf8mb4_0900_ai_ci` 同时忽略重音，PostgreSQL 的非确定性 collation 不能用于 `LIKE` 等操作，SQLite 只有 `NOCASE`（仅 ASCII）。同一个产品在不同数据库上会表现不同。
- 键列是固定 16 字节：每行多 16 字节，唯一索引里放的是定长键，不是变长名称。名称列在 MySQL 上保持逐字节比较（#468）。

### 碰撞上界

键是 SHA-256 的前 16 字节，输入是固定标签 `com.astercosm.forge.name_key/v1`，后面跟长度分帧的折叠名称（`aster_forge_crypto::Sha256Hasher` 对持久化摘要的要求）。碰撞只会让两个不同的名称被当成一个、拒绝第二个；查找总会用 `matches` 确认，所以不会返回错误的行。同一作用域里有 10^6 个名称时，出现任何碰撞的概率约 10^-27。刻意构造一对碰撞约需 2^64 次运算，而且这一对名称都是构造者自己选的；要挡住别人已经在用的某个名称需要第二原像，约 2^128 次运算。玩家名这种全局唯一的作用域也是如此。

### 折叠版本

键是持久化的，折叠实现因此被钉死：`icu_normalizer`、`icu_casemap` 以及它们的数据 crate `icu_normalizer_data`、`icu_casemap_data`、`icu_properties_data` 都写精确版本 `=2.4.0`（`icu_normalizer` 和它的数据始终启用，其余在 feature `name-key` 之后），三步共用一份 Unicode 18.0.0 数据。ICU4X 会发数据的补丁版本，而代码 crate 接受任何 `~2.4` 的数据，所以数据也要钉；Unicode 的稳定性政策冻结了已分配字符的折叠，固定向量看不到数据更新，只有精确钉住能挡住。代价：产品的依赖图里不能有高于 2.4.x 的 `icu_normalizer`、`icu_casemap` 或其数据（`idna` 目前要求 `^2.2`）。`tests/name_key.rs` 里有固定向量（德语 ß、土耳其语 İ/ı、希腊词尾 σ、NFC 与 NFD、连字、上面的 ΐ 例子）。更换折叠规则或 Unicode 数据意味着新标签（`/v2`）加一次重新计算所有键的产品迁移（`aster_forge_db_migration::NameKeyColumns::fill` 会重写和当前折叠不一致的键），绝不能是一次悄悄的依赖升级。

已有数据的迁移见 `aster_forge_db_migration` 的 `NameKeyColumns`：先做预检，有同一作用域内共享键的行就拒绝并列出全部；然后填充键列，最后产品自己把键列改成 `NOT NULL` 并换掉唯一索引。

## 错误边界

`ValidationError` 的契约：

- **`Display` 默认日志安全**：`{error}`、`%error`、`to_string()` 与 `message()` 只由字段标签和固定上限组成，不嵌入被校验的输入（邮箱、域名、文件名、非法字符本身都不会出现）。`Debug` 同样不含输入。因此 `aster_forge_logging::warn!(error = &error as &dyn std::error::Error, ..)` 在输入是个人数据时也安全，产品不需要逐个调用点审查。
- **`kind()`**：`ValidationErrorKind` 闭集，`ALL` 可枚举，serde 序列化为稳定的 snake_case 编码：`empty`、`too_short`、`too_long`、`control_char`、`whitespace`、`non_ascii`、`forbidden_char`、`reserved_name`、`malformed`。聚合、告警和错误分类以它为输入，不要匹配消息文本。
- **`field()`**：出错字段的标签，从不包含值。内置标签：`email`、`email policy domain`、`email policy list`、`name`、`blob key`；display 类型使用标记类型的 `NAME`。
- **`with_input()` / `input()`**：显式附带原始输入，仅供 UI / 管理端向提交者展示“哪一项坏了”。附带后 `Display`、`Debug` 仍然不含输入；`input()` 是唯一可能暴露个人数据的访问器，不要写进日志。`EmailPolicyList::from_items()` 和它的 `FromStr`（配置写入路径）会把出错条目附带在错误上。

各入口的类别：

| 入口 | 类别 |
| --- | --- |
| `DisplayText` | `too_long`、`control_char`、`forbidden_char` |
| `PublicAssetUrl` | `too_long`、`whitespace`、`control_char`、`forbidden_char`、`malformed` |
| `EmailPolicyList`（`FromStr`） | `malformed`（不是 JSON 字符串数组），或第一个非法条目的类别 |
| `validate_email` | `control_char`、`too_long`、`malformed`（每条结构规则一句消息：恰好一个 `@`、本地部分为空、域名为空、域名没有点、域名有空标签） |
| `NormalizedEmail::parse` | `control_char`、`forbidden_char`（格式字符、本地部分兼容字符）、`too_long`、`malformed`（同 `validate_email`，另加 UTS46 不接受的域名） |
| `normalize_email_policy_domain` | `empty`、`too_long`、`non_ascii`、`control_char`、`malformed` |
| `validate_name` | `empty`、`too_long`、`reserved_name`、`forbidden_char`、`control_char`、`malformed` |
| `storage_path_from_blob_key` | `too_short`、`non_ascii`、`control_char`、`forbidden_char`、`reserved_name` |

产品侧应该根据输入来源映射：

- API 参数错误。
- 配置错误。
- 表单字段错误。

不要把所有 validation failure 都当 internal error。

### Blob 分片安全

`storage_path_from_blob_key` 拒绝任一分片为 `..` 的 key，并拒绝含冒号的 Windows 路径/流歧义。正常 ASCII token 与分片布局不变；不要把任意用户文件名当作内部 blob key。原有数据不由 helper 自动迁移。

## 测试要求

- email trim、大小写、非法格式。
- display text trim、长度限制、控制字符。
- public asset URL 的空值、root path、http(s)、非法 scheme 和 whitespace。
- 文件名空值、保留名、非法字符、长度限制。
- copy name 对带扩展名、无扩展名、多字节字符的处理。
- 产品侧唯一性检查要有独立测试。
- 名称键：固定向量（键的十六进制值不能变）、规范等价和大小写变体共享键的属性测试、ASCII 名称等同于 ASCII 忽略大小写、sea-orm value trait 拒绝非 16 字节的值。
- 错误 `Display` / `Debug` 不含输入（含 `@` 的邮箱、超长域名、非 ASCII、Windows 保留名、控制字符、超长字符串），`kind()` 闭集与序列化稳定。

## 参考项目

- AsterDrive：文件名、复制文件、上传路径、邮箱字段和 branding 配置；文件和文件夹名称的名称键（AsterDrive#857，接入中）。
- AsterYggdrasil：账号邮箱、用户输入校验和 branding 配置；玩家名可以用名称键或纯小写键（AsterYggdrasil#174，待定）。
