---
title: "aster_forge_macros"
---

> API 参考：[docs.rs/aster_forge_macros](https://docs.rs/aster_forge_macros)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

## 用途边界

两个宏用同一种声明（`Variant => "value"`），区别只在于集合是开放还是封闭：

| | `wire_enum!` | `str_enum!`（#519） |
| --- | --- | --- |
| 集合 | 开放：协议值，未来版本会加新值 | 封闭：设置、存储列、CLI 参数 |
| 未知字符串 | 保留为 `Unknown(String)`，原样写回 | 拒绝，`StrEnumError` 列出允许的值，不含输入 |
| 生成 | Debug、Clone、PartialEq、Eq、Hash、Serde、两个方向的 `String` 转换 | Debug、Clone、Copy、PartialEq、Eq、Hash、`as_str`、`Display`、`FromStr`、`ALL`、Serde（经 `as_str` / `FromStr`） |

不包含 ACME、HTTP、数据库或产品业务状态机，也不需要 runtime component 注册。遇到未知值必须拒绝的地方（一个设置要在启动时拒绝非法存储值，#478；一个 CLI 参数要拒绝拼写错误）用 `str_enum!`，不要用 `wire_enum!` 再手动把 `Unknown` 当错误。

## Cargo feature 与接入

默认没有 feature 和生产依赖。调用方必须直接依赖名为 `serde` 的 Serde：`wire_enum!` 需要它的 `derive` feature，`str_enum!` 不需要。

### 存储列：sea-orm 的 `DeriveValueType`

`str_enum!` 类型直接用 sea-orm 自己的 `DeriveValueType` 做列（#524，47 于 2026-12-09 定）：`value_type = "String"` 模式经 `FromStr` / `Display` 读写，正是 `str_enum!` 生成的，宏也原样转发外层属性，所以每个值仍只写一次，Forge 不为此依赖 sea-orm。写法：

```rust
use sea_orm::entity::prelude::*;

aster_forge_macros::str_enum! {
    /// Media family a metadata record describes.
    #[derive(DeriveValueType)]
    #[sea_orm(value_type = "String", column_type = "String(StringLen::N(16))")]
    pub enum MediaMetadataKind {
        Image => "image",
        Audio => "audio",
        Video => "video",
    }
}
```

存进 sea-orm `Value` 的字符串和列类型与原来的 `DeriveActiveEnum` 写法（`rs_type = "String"`、同一个 `db_type`、每个变体一个 `string_value`）完全相同，未知字符串读取时拒绝（测试对比了两种写法）。`DeriveValueType` 不实现 `ActiveEnum`：原来的 `Expr::value(kind.to_value())` 改成 `Expr::value(kind)`，`EnumIter` 的 `iter()` 改成 `ALL`。

### API schema：feature `utoipa`

`#[schema_cfg(<谓词>)]` 写在最前面（类型自己的属性和 doc 注释之前），在 `#[cfg(<谓词>)]` 下生成 `PartialSchema` 和 `ToSchema`：字符串 schema，`enum` 列出各值，description 取类型的 doc 注释，组件名是类型名，与 `#[derive(ToSchema)]` 对同一 enum 的输出一致。utoipa 是 workspace 的版本，经 `aster_forge_macros::__private` 引用，调用方不需要为此依赖 utoipa。谓词在调用方 crate 里求值：AsterDrive 和 AsterYggdrasil 写 `all(debug_assertions, feature = "openapi")`，一直生成写 `all()`。没开 feature 时写了它，编译错误直接说出要开的 feature；这个错误也在同一个谓词后面，谓词为假（产品的 `openapi` 没开）时不报错，所以产品可以写 `openapi = ["aster_forge_macros/utoipa"]`，只在需要 schema 的构建里引入 utoipa。

```rust
aster_forge_macros::str_enum! {
    #[schema_cfg(all(debug_assertions, feature = "openapi"))]
    /// Media family a metadata record describes.
    pub enum MediaMetadataKind {
        Image => "image",
        Audio => "audio",
        Video => "video",
    }
}
```

description 和 derive 的规则一样：只读字符串字面量的 doc 属性（`#[doc = concat!(..)]` 不算），去掉每行末尾空白和所有非空行共有的缩进，按行用 `\n` 连接；没有 doc 属性就没有 description。变体的 doc 注释不进 schema。类型带 `#[deprecated]` 时 schema 标 `deprecated: true`，与 derive 相同。产品自己的宏包一层 `str_enum!` 时，属性要按 token 转发（`$(#[$($attribute:tt)*])*`）：`$attribute:meta` 片段对 `macro_rules!` 不透明，doc 注释进不了 schema（测试固定了这两种行为）。serde 的 `alias` 之类 `str_enum!` 表达不了的写法（一个值只有一种写法），迁移前由产品的 fixture 发现。

### 依赖版本

产品 workspace 统一维护依赖版本，成员只继承：

```toml
[workspace.dependencies]
aster_forge_macros = { git = "https://github.com/AsterCommunity/AsterForge" }
serde = { version = "1", features = ["derive"] }

# 成员 Cargo.toml:
# [dependencies]
# aster_forge_macros.workspace = true
# serde.workspace = true
```

生产接入固定已经发布到远端的 Forge revision；本地 path 联调不能作为已发布依赖的证据。

## 最小示例

```rust
use aster_forge_macros::wire_enum;

wire_enum! {
    /// Product-defined wire status.
    pub enum Status {
        /// Ready to proceed.
        Ready => "ready",
        /// Work in progress.
        Processing => "processing",
    }
}

assert_eq!(Status::from("ready".to_owned()), Status::Ready);
assert_eq!(Status::from("future".to_owned()), Status::Unknown("future".into()));
```

生成 Debug、Clone、PartialEq、Eq、Hash、Serialize、Deserialize，以及两个方向的 `From<String>` / `From<Enum> for String`。匹配严格区分大小写，不 trim、不改写未知字符串。非字符串输入返回 Serde 类型错误，不接受 enum 外部标签对象表示。

封闭集合：

```rust
use aster_forge_macros::str_enum;

str_enum! {
    /// How an upload resolves a name conflict.
    pub enum ConflictPolicy {
        /// Keep both, renaming the new one.
        Rename => "rename",
        /// Replace the existing one.
        Overwrite => "overwrite",
    }
}

assert_eq!("rename".parse::<ConflictPolicy>().unwrap(), ConflictPolicy::Rename);
assert_eq!(ConflictPolicy::Overwrite.as_str(), "overwrite");
let refused = "skip".parse::<ConflictPolicy>().unwrap_err();
assert_eq!(refused.to_string(), "ConflictPolicy must be one of: rename, overwrite");
```

`FromStr` 精确匹配、区分大小写、不 trim；其他字符串返回 `StrEnumError`，`type_name()` 和 `allowed()` 给出类型名和允许的值，`Display` 不含输入。`ALL` 按声明顺序列出所有变体，`as_str` 和 `ALL` 的可见性与 enum 相同。Serde 经 `as_str` / `FromStr` 读写字符串，非字符串和未知值都拒绝：未知字符串的错误是 `StrEnumError` 的文本，不含输入；非字符串（数字、布尔、null、数组、对象）得到反序列化器自己的类型错误，可能显示输入（serde_json 会写 ``invalid type: integer `1` ``）。用作运行时设置时再加一行 `impl aster_forge_config::system::SettingValue`（`VALUE_TYPE` 为 `StringEnum`），见 [aster_forge_config](/crates/aster_forge_config/)。

## 声明与错误边界

至少需要一个已知变体。`wire_enum!` 的 `Unknown` 是保留名称；两个宏里值重复都会产生编译错误，`str_enum!` 的空字符串值也是编译错误。已知变体元数据用于文档，不支持单变体 cfg 或自定义 Serde 表示；条件开关作用于整个宏调用。生成代码的 derive、类型和函数都用明确的 std/core/serde 路径（`Self::as_str` 而不是方法调用），避免调用方类型、trait 同名或缺少 prelude 导致捕获。

未知字符串不代表可信、可执行或成功。响应体大小限制、协议状态判断、错误呈现及日志脱敏由调用方负责。手动构造 `Unknown("ready".into())` 序列化后再读取会得到已知变体 Ready；无损保证针对 wire 字符串，不保证人为构造的非规范 enum 变体身份。

## 测试要求

- 已知值及未知值的 String/JSON 往返；大小写、空值、Unicode、控制字符及长字符串。
- 拒绝 null、数字、布尔、对象和数组；不静默转换类型。
- 调用方遮蔽 String/From（`wire_enum!`）或 String/FromStr/Display/Result、提供同名 `as_str(&self)` trait 方法、或在 `#[no_implicit_prelude]` 模块里调用（`str_enum!`）时依然可展开且行为不变。
- 重复 wire 值、保留名称和空声明的 compile-fail 测试；`str_enum!` 另有空值的 compile-fail 测试。
- `str_enum!`：每个值经 `as_str` / `Display` / `FromStr` / Serde 往返，其他字符串（大小写、空白、空串）都被拒绝且错误不含输入，非字符串 JSON 也被拒绝；`as_str` 和 `ALL` 在声明模块外按 enum 的可见性可用；用作设置时通过 `aster_forge_config::testing::assert_setting_round_trips`。
- `DeriveValueType`（sea-orm 为 dev-dependency）：每个值存进 `Value` 的字符串和列类型与 `DeriveActiveEnum` 写法相同，两种写法互相读回，未知字符串被拒绝。
- `utoipa`：与 `#[derive(ToSchema)]` 对同一 enum（serde 改名到相同值）的 schema JSON 和组件名逐一相等，包括无 doc、空 doc、缩进 doc 和非字面量 doc；谓词为假时不生成实现。
- 不开 feature 时 `#[schema_cfg(..)]` 有一个 compile-fail doctest，谓词为假时不开 feature 也能编译（`doctests` 测试集跑默认构建的 doctest）；`#[deprecated]` 类型、按 token 和按 `meta` 转发属性的外层宏也对比了 derive。
- 通过消费者测试验证实际协议枚举的已知值与执行策略。

```sh
cargo test -p aster_forge_macros --locked
cargo test -p aster_forge_macros --locked --all-features
cargo clippy -p aster_forge_macros --all-targets --all-features --locked -- -D warnings
```

## 参考项目

AsterACME 是首个本地消费者：core 声明资源状态，上层声明 challenge wire 类型；方法选择和状态机仍由 AsterACME 实现。尚无生产部署验收记录。
