---
title: "aster_forge_crypto"
---

> API 参考：[docs.rs/aster_forge_crypto](https://docs.rs/aster_forge_crypto)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_crypto` 收纳跨项目共享的密码哈希、带密钥消息认证、摘要工具、常量时间比较和版本化
authenticated secret envelope。

## 适用场景

- Argon2 密码哈希。
- 密码校验。
- 密码哈希工作因子、验证资源上限和渐进重哈希判断。
- SHA-256 digest 和 hex 编码。
- HMAC-SHA-1（只用于 TOTP/HOTP）/256/384/512 签名和验签。
- 带密钥的存储摘要（`HmacSha256Key`，可由 `MasterKey` 按标签派生）。
- 可流式更新、可按长度分帧写入字段的 SHA-256 hasher（`Sha256Hasher`）。
- 常量时间比较 secret 与已存的 secret 摘要（`constant_time_eq`）。
- 使用 AES-256-GCM 与 HKDF-SHA256 持久化产品 secret。

不适合放在这里的内容：

- 产品密码策略。
- 登录失败锁定。
- 密码重置 token。
- 加密密钥管理。
- 产品 master-key 长度、trim、来源、轮换和 KMS 策略。

## Cargo 接入

```toml
[dependencies]
aster_forge_crypto = { git = "https://github.com/AsterCommunity/AsterForge", features = ["password", "sha256", "hmac", "secret-envelope"] }
```

默认 features 为空，`bytes_to_hex`、`constant_time_eq` 和错误分类始终可用（`constant_time_eq` 基于 `subtle`，它在每个构建里都是依赖）。按需选择：

| Feature | API 与依赖 |
| --- | --- |
| `password` | Argon2id、PHC 校验和密码策略；只引入 Argon2 |
| `sha256` | SHA-256 digest（`sha256_hex`）和增量 hasher `Sha256Hasher` |
| `hmac` | HMAC-SHA-1/256/384/512 的统一类型化 API（`HmacAlgorithm`、`hmac_sign`、`hmac_verify`）和带密钥存储摘要 `HmacSha256Key`（同时开 `master-key` 时可用 `HmacSha256Key::derive`），同时启用 `sha256` |
| `master-key` | 校验型 `MasterKey`、生成与 HKDF-SHA256 子密钥（`derive_subkey`）；同时启用 `sha256`，不引入 AEAD |
| `serde` | `MasterKey` 的 `Serialize`/`Deserialize`（隐含 `master-key`）；序列化会写出 key，只用于配置存储，不能记录或返回（#999） |
| `secret-envelope-format` | 只检查 envelope 文本格式的 `SecretEnvelope`（不需要 key、不解密）；只引入 base64 |
| `secret-envelope` | 现有 v1 AES-256-GCM/HKDF-SHA256 envelope 与绑定用途的 `SecretSealer`；同时启用 `master-key` 和 `secret-envelope-format` |

未启用的算法模块和 API 不参与编译，算法及持久化格式不改变。

Forge 中只有本 crate 依赖哈希、MAC 和常量时间比较的实现（`sha2`、`sha1`、`hmac`、`hkdf`、`subtle` 等），其他 Forge crate 一律通过这里的 API 计算（RFC 0001 2026-12-08 修订）；`scripts/ci/check-crate-layers.py` 拒绝其他 crate 直接依赖这些库，唯一的例外是 `aster_forge_utils` 为 Gravatar 使用的 `md-5`。`aster_forge_auth/password` 只领取 `password`；external-auth 的 state/token 摘要只领取 `sha256`。
这是 alpha.1 之后的 feature 收紧；旧消费者须显式补齐 feature，不能依赖 workspace 里其他成员的 feature 合并。HTTP 的 rustls/AWS-LC 是 TLS provider 选择，与这里的算法能力选择分别配置。

## 密码哈希

```rust
use aster_forge_crypto::{PasswordHashPolicy, hash_password, verify_password};

let policy = PasswordHashPolicy::default();
let hash = hash_password(password, &policy)?;
let verification = verify_password(password, &hash, &policy)?;
if verification.needs_rehash() {
    // 存回 hash_password(password, &policy) 的新哈希：旧参数的哈希随登录升级。
}
```

只有这一对入口，都要传策略：没有"默认策略、只返回 bool"的简写，所以调用方拿得到 `needs_rehash`，不会悄悄丢掉升级信号（#614）。

默认策略显式固定为 RFC 9106 第二推荐项：

```text
algorithm = Argon2id
version = 19
memory = 64 MiB
iterations = 3
parallelism = 4
output = 32 bytes
salt = 16 random bytes
```

默认验证资源上限与默认工作因子相同。旧的 Forge 默认值
`m=19456 KiB, t=2, p=1` 仍可验证，并会被标记为需要重哈希；超过验证上限的 PHC
参数会在 Argon2 分配工作内存前被拒绝。

返回错误类型是 `CryptoError`。密码不匹配返回 `PasswordHashVerification::Mismatch`（三态枚举 `Mismatch` / `Match` / `MatchNeedsRehash`，`is_valid()`、`needs_rehash()` 读取，#614）；格式错误、不支持的算法或版本、非法参数和超出资源上限返回错误。产品侧应该把错误映射成内部错误，不要把底层失败细节直接暴露给用户。

## 自定义工作因子与验证上限

新哈希参数和验证上限是两个独立边界：

```rust
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
    hash_password, verify_password,
};

let work_factor = PasswordHashWorkFactor::new(
    96 * 1024, // memory KiB
    3,         // iterations
    4,         // parallelism
    32,        // output bytes
)?;
let limits = PasswordHashVerificationLimits::new(
    128 * 1024,
    5,
    8,
    64,
)?;
let policy = PasswordHashPolicy::new(work_factor, limits)?;

let hash = hash_password(password, &policy)?;
let verification = verify_password(password, &hash, &policy)?;
if verification.needs_rehash() {
    // 产品侧在自己的事务、审计和错误边界内更新持久化 hash。
}
```

`PasswordHashPolicy::new` 会拒绝“新哈希工作因子高于自身验证上限”的无效组合。验证上限应该按单实例内存预算、认证并发限制和实际部署硬件设置，而不是只看单次 benchmark。

Argon2 是同步 CPU/内存工作。Actix/Tokio 产品应该在产品运行时边界控制认证速率和并发；提高工作因子时，同时核对 blocking worker、semaphore 和实例内存预算。

## SHA-256

常用 API：

- `sha256_hex(data)`
- `bytes_to_hex(bytes)`
- `Sha256Hasher`：`new()`、`update(bytes)`、`update_framed(bytes)`、`finalize()`（32 字节）、`finalize_hex()`

`Sha256Hasher` 适合文件上传、流式读取或对象存储校验场景，产品侧仍然负责读取 chunk、处理 IO 错误和决定 hash 字段如何持久化。它也是持久化摘要的规范编码入口：先 `update` 一个固定、带版本的标签，再用 `update_framed` 写入各字段（字段写成 `u64` 大端长度加字节），字段之间不会串位，`("ab", "c")` 和 `("a", "bc")` 的摘要不同。Forge 的审计、邮件 outbox 请求摘要和邮件 `Message-ID` 都按这个方式计算。

```rust
use aster_forge_crypto::Sha256Hasher;

let mut hasher = Sha256Hasher::new();
hasher
    .update(b"com.example.product/request/v1")
    .update_framed(address.as_bytes())
    .update_framed(template.as_bytes());
let digest: [u8; 32] = hasher.finalize();
```

裸 SHA-256 适合内容摘要和高熵随机 token 的查找摘要，不适合密码、短验证码、PIN、低熵 recovery code 或需要防篡改的消息。

需要带密钥的稳定摘要（短验证码、邮箱地址这类只存摘要、但能被枚举的值）时使用 `HmacSha256Key`：

```rust
use aster_forge_crypto::HmacSha256Key;

// 由 master key 按固定、带版本的标签派生（同时需要 `master-key`），或用 `HmacSha256Key::new`
// 传入任意非空的独立 secret（空 key 返回 `None`；超过一个 SHA-256 分组的 key 按 RFC 2104 先
// 做 SHA-256，较短者零填充）。
let key = HmacSha256Key::derive(&master_key, "com.example.product/code-hash/v1");
let stored = key.mac_hex(&[b"code\n", purpose.as_bytes(), b"\n", code.as_bytes()]);
assert!(key.verify(&[b"code\n", purpose.as_bytes(), b"\n", code.as_bytes()], &key.mac(&[b"code\n", purpose.as_bytes(), b"\n", code.as_bytes()])[..]).is_ok());
```

`mac_hex` 对各部分的拼接计算 HMAC-SHA-256，返回 64 位小写 hex，不会失败；`mac` 返回 32 字节 tag（`Zeroizing<[u8; 32]>`）。`verify(parts, tag)` 以常数时间校验 tag，错误或截断/加长的 tag 返回 `CryptoError::MacMismatch`（没有可忽略的 `Ok(false)`）；三者的各部分都不分帧，调用方用固定分隔符把它们隔开。key 以 HMAC 实际使用的单个 SHA-256 分组保存（不超过分组的 key 零填充，更长的 key 先取 SHA-256；`MIN_BYTES` 是 1，没有上限），clone 共享同一份内存，最后一份释放时清零，`Debug` 不显示 key。`aster_forge_auth` 的验证码哈希（`CodeHashKey`）和冷却摘要（`CooldownKey`）就是它。

原始 tag 用一个类型化 API：`hmac_sign(HmacAlgorithm::Sha1 | Sha256 | Sha384 | Sha512, key, data)` 返回 `HmacTag`（`as_bytes()` 取字节），`hmac_verify(algorithm, key, data, tag)` 以常数时间校验完整 tag，不匹配（包括被截断或长度不对的 tag）返回 `CryptoError::MacMismatch`，所以 `?` 直接拒绝，没有 `Ok(false)` 这种可以被忽略的结果。`HmacAlgorithm::Sha1` 只用于协议规定 SHA-1 的场景（TOTP/HOTP，RFC 6238、RFC 4226，认证器 App 按 SHA-1 实现）；HMAC-SHA-1 作为 MAC 仍然安全，新设计用 SHA-256。

产品负责提供高熵、用途隔离的 key，并负责 key 的加载、轮换和持久化策略。HMAC-SHA-256 不替代人类密码的 Argon2id。

## 常量时间比较

`constant_time_eq(left: &[u8], right: &[u8]) -> bool` 是 Forge 与产品比较 secret 的唯一入口：token、验证码、凭据，以及从数据库读出的 secret 摘要。不要用 `==` 比较这些值，它在第一个不同的字节处返回；也不要在产品里另写一份或直接依赖 `subtle`。

```rust
use aster_forge_crypto::constant_time_eq;

let matches = constant_time_eq(presented_hash.as_bytes(), stored_hash.as_bytes());
```

长度不是 secret：长度不同立即返回 `false`，所以比较的应是长度公开的值（定长摘要、固定格式的 token）。Forge 内部的 TOTP 码、验证 token/码的摘要、`MasterKey` 的 `PartialEq`、CSRF token 和 metrics Basic 用户名都走它；下面的 `TokenHash` 的比较也建在它上面。

## 已存 secret 的摘要（`TokenHash`）

feature `sha256`。`TokenHash::of(secret: &str)` 返回只以摘要保存、之后再次出示的 secret（OAuth/OIDC `state`、flow token、浏览器绑定 proof、登录流程 proof）的 SHA-256，64 位小写 hex（#437，从 `aster_forge_external_auth::normalize` 移来，存储形式不变）。它只能由 `of` 构造，没有从摘要字符串构造的入口：从数据库读出的列始终作为 `&str` 参与比较，不会变成 `TokenHash`，所以原始 token 或无关的列不会被当成摘要。

- 持久化与查询：`as_str()`（查询参数）或 `String::from(hash)` / `.into()`（`Set(..)` 写入列）。
- 比较一律常量时间（`constant_time_eq`）：`TokenHash == TokenHash`，以及与已存列比较的 `PartialEq<str>` / `PartialEq<&str>`，摘要写在左边。
- 适用于高熵 secret（无 key 的摘要足以保护）；短或可猜的值（数字验证码）要用带 key 的摘要，例如 `aster_forge_auth` 的验证码（HMAC）。

```rust
use aster_forge_crypto::TokenHash;

// 写入：只存摘要。
browser_binding_hash: Set(Some(TokenHash::of(&proof).into())),
// 查询：按摘要找行。
find_active_by_flow_token_hash(db, TokenHash::of(&flow_token).as_str()).await?;
// 比较：已存列（Option<String>）与本次请求出示的 proof。
flow.browser_binding_hash.as_deref().is_some_and(|stored| TokenHash::of(&proof) == stored)
```

产品不要再用 `==` 比较这些字符串，也不要为此直接依赖 `subtle`，更不要只为这个类型依赖 `aster_forge_external_auth`。

## Versioned secret envelope

```rust
use aster_forge_crypto::{decrypt_secret, encrypt_secret};

const CONTEXT: &[u8] = b"product:credential:v1";
let envelope = encrypt_secret(master_key, CONTEXT, aad, plaintext)?;
let plaintext = decrypt_secret(master_key, CONTEXT, aad, &envelope)?;
```

当前格式固定为 `v1:<base64url nonce>:<base64url ciphertext>`，使用 HKDF-SHA256 以显式
`context` 派生 AES-256-GCM key，并使用调用方提供的 AAD。`context` 和 AAD 都是持久化
协议的一部分；已有值不能静默重命名。解析会严格拒绝未知版本、额外字段、非法
base64url、错误 nonce 长度和认证失败。

**输入长度是调用方契约（A08-1）**：`encrypt_secret` 的 plaintext、`decrypt_secret` 的 envelope
文本以及 `SecretEnvelope::parse`/格式解析都没有内置长度上限；解析会在 AES-GCM 认证之前切分
文本并按输入线性分配、base64 解码密文。存储列宽是常见的第一道边界；如果 envelope 来自不可信输入
（上传、导入文件），调用方必须先限长再调用。

`encrypt_secret` / `decrypt_secret` 本身不校验 key。产品代码使用校验型主密钥和绑定
用途的 sealer（#145），不要自己写长度检查：

```rust
use aster_forge_crypto::{MasterKey, SecretContext, SecretSealer};

const MFA_SECRET: SecretContext = SecretContext::new("asterdrive:mfa-secret:v1");

// 启动时校验一次，失败就拒绝启动；previous 是轮换前的 key，只在轮换期间配置。
let mut sealer = SecretSealer::new(MFA_SECRET, MasterKey::new(std::mem::take(&mut config.mfa_secret_key))?);
if let Some(previous) = config.mfa_previous_secret_key.take() {
    sealer = sealer.with_previous(MasterKey::new(previous)?);
}
let envelope = sealer.seal(aad, secret)?;
let opened = sealer.open(aad, &envelope)?;
if opened.sealed_with() == SealedWith::Previous { /* 用当前 key 重新 seal 并保存，完成轮换 */ }
```

- **fail-fast**：`MasterKey::new` 是唯一的校验规则：32 到 1024 字节的可打印 ASCII，首尾不能有
  空白（不会被 trim，key 字节原样使用，已有 envelope 保持可读），至少 8 个不同字符（拒绝重复字符
  或短模式）。失败返回 `MasterKeyProblem`（先报首尾空白，再报长度），`Display` 说明问题和修法、
  不含 key。产品在启动时校验，任何 `MasterKeyProblem` 都拒绝启动；没有"警告后继续"模式。
  `MasterKey` 实现 `FromStr<Err = MasterKeyProblem>`（同一套校验）；`Display` 保持脱敏，因此它不能作为
  `SettingValue` 存进 system config。feature `serde` 下还实现 `Serialize`/`Deserialize`，供配置字段直接使用
  （`Deserialize` 校验失败只报问题、不回显 key；`Serialize` 输出 key 本身，只用于配置存储，#999）。
  `CryptoError` 不随 feature 增减变体。`MIN_MASTER_KEY_DISTINCT_BYTES = 8` 只是启发式，不是熵
  度量（A08-6）：64 位 hex 只用 8 个不同字符循环也能通过，别把通过校验当强度保证；key 必须来自
  `MasterKey::generate()` 或同等随机源。
- `MasterKey::generate()` 生成 32 字节系统随机数的小写 hex（64 字符），供写回配置；
  `Debug` / `Display` 脱敏，`MasterKey` 自己持有的那份内存在 drop 时清零（`zeroize`）。它清不掉
  调用方别处保留的副本，所以把配置里的字符串移交（`take`）而不是 `clone`。
- `derive_subkey(label)` 是 HKDF-SHA256（无 salt，IKM 为 key 字节，info 为固定且带版本的
  label），同一 key 和 label 结果确定，不同 label 互相独立。
- `SecretSealer` 绑定一个 `SecretContext`（HKDF info）：一种用途的 sealer 打不开另一种用途的
  envelope，previous key 回退也一样。`with_previous` 只用于解密回退，`OpenedSecret::sealed_with()`
  报告由哪把 key 打开（`SealedWith::{Current, Previous}`）；非认证类错误（格式错误、未知版本）不会回退重试。明文在 `OpenedSecret`
  drop 时清零。早于 `MasterKey` 校验的 legacy 原始 key 不是 sealer：旧 envelope 用 `decrypt_secret`
  直接以原始 key 字节打开并一次性重封，之后用校验型 `MasterKey` 构造的 sealer 写入（#999）。
- **轮换义务与时限（A08-3）**：`SealedWith::Previous` 只表示"这把 key 还能开，请用当前 key 重封
  并写回，以完成轮换"。在全部重封完成之前，previous key 必须继续配置并常驻进程内存，每次用当前
  key 认证失败的 `open` 都会多付一次 HKDF + AES-GCM 尝试；如果在重封完成前撤掉 previous key，
  剩余旧 envelope 将永久不可读。轮换窗口多长、如何找出未重封的 secret、何时停用 previous key
  是产品的策略；Forge 不记录 previous key 的使用次数，也不设 TTL。
- **格式不变**：sealer 写出的就是 `encrypt_secret` 的 v1 envelope，用同样的 key 字节和 context
  能读出 `encrypt_secret` 写过的所有 envelope，旧版本的 `decrypt_secret` 也能读 sealer 写的
  envelope。`tests/secret_sealer_legacy.rs` 用升级前 `encrypt_secret` 生成的冻结 fixture
  （Drive 的 MFA 与存储凭据、Ygg#102 的签名私钥）锁住这一点。
- 生成缺失 key 并写回 `config.toml` 见 `aster_forge_config` 的 `generated-secrets` feature。

升级注意（breaking）：之前不满足上述规则的 key（短于 32 字节、首尾空白、少于 8 个不同字符、
非可打印 ASCII）现在会拒绝启动。产品各自生成的 64 位 hex key 不受影响。Drive 的存储凭据
wrapper 之前会 trim key，去掉配置里的首尾空白后旧 envelope 仍可读；MFA wrapper 之前不 trim、
也不检查长度，用带首尾空白或过短的 key 加密的数据无法再用任何 `SecretSealer` 打开。这些数据
仍可恢复：迁移时用 `decrypt_secret` 和旧 key 的原始字节解密，再用合法 key `seal`（或让用户
重新绑定 MFA）。`MasterKey` 对正在使用的 key 的校验不放宽。

**只检查格式**：`SecretEnvelope::parse(text)`（也实现 `FromStr`/`Display`，feature `secret-envelope-format`）确认一段已存文本是格式正确的 v1 envelope：三段、nonce 是 12 字节、密文至少 16 字节（GCM tag 的长度，空明文的密文正好 16 字节）、都是无填充 URL-safe base64；不需要 key，也不验证内容（只有用 key 打开才认证）。它是 envelope 格式唯一的解析器，`decrypt_secret` 用的也是它。用途是在没有 key 的地方拒绝明文，比如“以密封形式存的配置”的写入检查（#522）。错误只有 `InvalidSecretEnvelope` / `UnsupportedSecretEnvelopeVersion`，`Debug` 不打印 envelope。`parse` 同样没有长度上限，不可信输入先限长（A08-1）。`SecretEnvelope` 的 `PartialEq` 是普通比较：密文不是秘密，不需要常时比较；持有秘密的 `MasterKey` 才手写常时 `PartialEq`，不要把前者的 derive 当模板（A08-2）。

产品负责 key 的配置字段名、加载、实体相关 AAD、错误映射和把旧明文值升级为 envelope。
`CryptoError` 的 secret-envelope variants 只暴露稳定分类，不包含 master key、AAD、
plaintext 或 ciphertext。

### 产品接入

| 产品路径 | 现在 | 接入后 |
| --- | --- | --- |
| Drive 存储凭据（`services/storage_policy/credential/crypto.rs`） | trim 后检查 ≥ 32 字符，调用时才校验 | 启动时 `MasterKey::new(storage_credential_secret_key)`，持有 `SecretSealer::new(STORAGE, ..)`；删掉 `validate_master_key` |
| Drive MFA（`services/auth/mfa/crypto.rs`） | 无长度检查 | 启动时 `MasterKey::new(mfa_secret_key)`，持有 `SecretSealer::new(MFA, ..)`，获得同一套校验 |
| Ygg 签名私钥（AsterYggdrasil#102） | 明文 PEM | 新增 `signature_key_secret_key`，`SecretContext::new("asteryggdrasil:signature-private-key:v1")`，AAD `system_config:yggdrasil_signature_private_key` |

context 和 AAD 字符串保持原样，已有 envelope 无需迁移。

## 接入边界

密码策略应该留在产品层，例如：

- 最小长度。
- 是否允许弱密码。
- 是否需要旧 hash 迁移。
- 登录失败提示。
- HMAC key 的来源、用途隔离和轮换。
- secret-envelope master key 的来源和轮换节奏（字符与长度规则统一由 `MasterKey` 实施）。
- 各用途稳定且互不相同的 HKDF context，以及实体相关 AAD。
- Argon2 的产品并发上限与等待/立即拒绝策略（blocking/semaphore 执行机制见 `aster_forge_auth/password`）。

Forge 只保证同一套哈希实现被多个项目复用。

## 测试要求

- 同一密码能通过 `verify_password`。
- 错误密码校验失败。
- 默认 hash 明确编码 RFC 9106 第二推荐参数。
- 旧工作因子验证成功并返回 `needs_rehash`。
- 超过验证上限的 `m`、`t`、`p` 和输出长度在计算前被拒绝。
- 不支持的算法、版本和损坏 PHC 返回错误，而不是伪装成密码不匹配。
- SHA-256 输出与固定向量一致。
- `constant_time_eq` 覆盖相等、任一位置任一位不同、长度不同（含前缀与空输入）和二进制输入。
- 三种 HMAC 算法的输出与 RFC 4231 固定向量一致。
- 产品侧密码策略测试不要搬到 Forge。
- secret envelope 覆盖空、binary、较大 plaintext、wrong key/context/AAD、篡改、截断、
  非法 nonce、未知版本和固定兼容 fixture。
- `MasterKey` 覆盖长度 31/32/33/1024/1025、首尾空白（含各种 Unicode 空白）、非可打印 ASCII、
  不同字符数 7/8 边界、错误信息脱敏且给出修法、子密钥固定向量。
- `SecretSealer` 覆盖 context 隔离（含 previous key 回退）、previous key 回退与 `SealedWith`、
  以及升级前 `encrypt_secret` 生成的冻结 fixture；产品新增 context 时把它的 fixture 加进
  `tests/secret_sealer_legacy.rs`。

## 参考项目

- AsterDrive：分享密码、用户认证密码可以参考此 crate 的接入方式。
- AsterYggdrasil：用户认证路径适合看错误映射如何保留产品文案。
