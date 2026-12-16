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
| 生成 | Debug、Clone、PartialEq、Eq、Hash、借用的 `as_str(&self) -> &str`、`Display`、`From<String>`、Serde（`Serialize` 写 `as_str`；`Deserialize` 只收字符串，经 `From<String>`） | Debug、Clone、Copy、PartialEq、Eq、Hash、`as_str`、`Display`、`FromStr`、`ALL`、Serde（`Serialize` derive，每个变体 `#[serde(rename = 值)]`；`Deserialize` 只收字符串，经 `FromStr`） |

不包含 ACME、HTTP、数据库或产品业务状态机，也不需要 runtime component 注册。遇到未知值必须拒绝的地方（一个设置要在启动时拒绝非法存储值，#478；一个 CLI 参数要拒绝拼写错误）用 `str_enum!`，不要用 `wire_enum!` 再手动把 `Unknown` 当错误。

## Cargo feature 与接入

没有 feature 和生产依赖。调用方必须直接依赖名为 `serde`、开了 `derive` feature 的 Serde（两个宏都要）。产品 workspace 统一维护依赖版本，成员只继承：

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
assert_eq!(Status::Ready.as_str(), "ready");
assert_eq!(Status::Unknown("future".into()).to_string(), "future");
```

生成 Debug、Clone、PartialEq、Eq、Hash、`as_str(&self) -> &str`、`Display`、`From<String>`、Serialize、Deserialize（#867）。`as_str` 借用：已知变体返回它的值，`Unknown` 返回原样保存的字符串；可见性与 enum 相同；因为要借用 `Unknown` 里的字符串，它不是 `const`，签名也和 `str_enum!` 的 `as_str(self) -> &'static str`（类型是 `Copy`）不同。`Display` 写 `as_str`，`Serialize` 直接写 `as_str`（不再像 serde 的 `into` 那样先克隆）。没有 `From<Enum> for String`：只读用 `as_str()`，要拥有的字符串用 `to_string()`，原来的 `String::from(x.clone())` 改成 `x.as_str()`。匹配严格区分大小写，不 trim、不改写未知字符串。非字符串输入返回 Serde 类型错误，不接受 enum 外部标签对象表示。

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

`FromStr` 精确匹配、区分大小写、不 trim；其他字符串返回 `StrEnumError`，`type_name()` 和 `allowed()` 给出类型名和允许的值，`Display` 不含输入。`ALL` 按声明顺序列出所有变体，`as_str` 和 `ALL` 的可见性与 enum 相同。`Serialize` 是 derive 出来的，每个变体带 `#[serde(rename = 值)]`，值只写一次，读 serde 属性的其他 derive（utoipa 的 `ToSchema`）也看得到；`Deserialize` 手写，只收字符串、经 `FromStr`：未知字符串的错误是 `StrEnumError` 的文本，不含输入，serde 的 map 形式（`{"fast": null}`）也拒绝；非字符串（数字、布尔、null、数组、对象）得到反序列化器自己的类型错误，可能显示输入（serde_json 会写 ``invalid type: integer `1` ``）。用作运行时设置时再加一行 `impl aster_forge_config::system::SettingValue`（`VALUE_TYPE` 为 `StringEnum`），见 [aster_forge_config](/crates/aster_forge_config/)。

## 存储列与 API schema

`str_enum!` 原样转发类型和变体上的属性，所以 utoipa schema 和 sea-orm 列都用它们自己的 derive，写在宏里面；`str_enum!` 不依赖这两个库（#524，47 于 2026-12-09 定）。

- **schema：** 一行 `#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]`。utoipa 的 derive 读 `str_enum!` 生成的 `#[serde(rename = 值)]`，所以 schema 的 `enum` 就是声明的值，与变体名无关（`WebDav => "webdav"` 也对），不需要 `rename_all` 或逐个例外。
- **列：** sea-orm 的 `DeriveValueType`，`value_type = "String"`。它经 `FromStr` / `Display` 读写，存进 `Value` 的正是声明的字面量，未知字符串读取时被拒绝；列类型由 `column_type` 给出。它不实现 `ActiveEnum`：原来的 `Expr::value(kind.to_value())` 改成 `Expr::value(kind)`，`EnumIter` 的 `iter()` 改成 `ALL`。

```rust
use sea_orm::entity::prelude::*;

aster_forge_macros::str_enum! {
    /// How a remote node is reached.
    #[derive(DeriveValueType)]
    #[sea_orm(value_type = "String", column_type = "String(StringLen::N(16))")]
    #[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
    pub enum Transport {
        Http => "http",
        WebDav => "webdav",
    }
}
```

`aster_forge_macros` 的 `tests/str_enum_schema.rs`（schema 的 `enum` 等于 `ALL` 经 `as_str`，含不是变体名 snake_case 的值）和 `tests/str_enum_value_type.rs`（每个值经 `Value` 往返、与 `DeriveActiveEnum` 写法存的字符串和列类型相同、未知字符串被拒绝）是产品 fixture 可以照抄的模板。值必须是字符串字面量（原始字符串 `r".."` 也可以）。serde 属性由 `str_enum!` 自己写：调用方在类型或变体上写 `#[serde(..)]`（包括 `cfg_attr` 里的）编译失败，因为 `alias`、`other`、`skip` 会让 serde 和声明的值不一致；一个值多种写法的情况 `str_enum!` 不支持。产品自己的宏包一层 `str_enum!` 时，值按 token 转发（`$value:tt`），不要用 `$value:literal` 片段：utoipa 看不透转发的 `literal` 片段，schema 会无声地列出变体名（测试固定了这个行为），所以产品 fixture 必须断言 schema 的 `enum` 等于 `ALL` 经 `as_str`。

## 声明与错误边界

至少需要一个已知变体。`wire_enum!` 的 `Unknown` 是保留名称；两个宏里值重复都会产生编译错误，`str_enum!` 的空字符串值也是编译错误。已知变体元数据用于文档，不支持单变体 cfg 或自定义 Serde 表示；条件开关作用于整个宏调用。生成代码的 derive、类型和函数都用明确的 std/core/serde 路径（`Self::as_str` 而不是方法调用），避免调用方类型、trait 同名或缺少 prelude 导致捕获。

未知字符串不代表可信、可执行或成功。响应体大小限制、协议状态判断、错误呈现及日志脱敏由调用方负责。手动构造 `Unknown("ready".into())` 序列化后再读取会得到已知变体 Ready；无损保证针对 wire 字符串，不保证人为构造的非规范 enum 变体身份。

## 测试要求

- 已知值及未知值的 String/JSON 往返；大小写、空值、Unicode、控制字符及长字符串。
- 拒绝 null、数字、布尔、对象和数组；不静默转换类型。
- 调用方遮蔽 String/From（`wire_enum!`）或 String/FromStr/Display/Result（`str_enum!`）、提供同名 `as_str(&self)` trait 方法、或在 `#[no_implicit_prelude]` 模块里调用（两个宏都有）时依然可展开且行为不变。
- `wire_enum!`：已知值和未知字符串的 `as_str`、`Display` 与 wire 字符串相同，Serde 写出的也是它并读回同一个值；`as_str` 在声明模块外按 enum 的可见性可用。
- 重复 wire 值、保留名称和空声明的 compile-fail 测试；`str_enum!` 另有空值的 compile-fail 测试。
- `str_enum!`：每个值经 `as_str` / `Display` / `FromStr` / Serde 往返，其他字符串（大小写、空白、空串）和 serde 的 map 形式都被拒绝且错误不含输入，非字符串 JSON 也被拒绝；调用方的 `#[serde(..)]` 编译失败；`as_str` 和 `ALL` 在声明模块外按 enum 的可见性可用；用作设置时通过 `aster_forge_config::testing::assert_setting_round_trips`。
- 存储列与 schema 两种写法：`DeriveValueType` 每个值经 `Value` 往返且与 `DeriveActiveEnum` 写法一致、拒绝未知字符串；调用方写的 utoipa derive 得到的 schema `enum` 等于声明的值（sea-orm、utoipa 是 dev-dependency）。
- 通过消费者测试验证实际协议枚举的已知值与执行策略。

```sh
cargo test -p aster_forge_macros --locked
cargo clippy -p aster_forge_macros --all-targets --locked -- -D warnings
```

## 参考项目

AsterACME 是首个本地消费者：core 声明资源状态，上层声明 challenge wire 类型；方法选择和状态机仍由 AsterACME 实现。尚无生产部署验收记录。
