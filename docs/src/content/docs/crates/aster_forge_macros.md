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

没有 feature 和生产依赖。调用方必须直接依赖名为 `serde` 的 Serde：`wire_enum!` 需要它的 `derive` feature，`str_enum!` 不需要。产品 workspace 统一维护依赖版本，成员只继承：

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

## 存储列与 API schema

`str_enum!` 原样转发类型和变体上的属性，所以 sea-orm 列和 utoipa schema 都用它们自己的 derive，写在宏里面；`str_enum!` 不依赖这两个库（#524，47 于 2026-12-09 定）。

- **列：** sea-orm 的 `DeriveValueType`，`value_type = "String"`。它经 `FromStr` / `Display` 读写，存进 `Value` 的正是声明的字面量，未知字符串读取时被拒绝；列类型由 `column_type` 给出。它不实现 `ActiveEnum`：原来的 `Expr::value(kind.to_value())` 改成 `Expr::value(kind)`，`EnumIter` 的 `iter()` 改成 `ALL`。
- **schema：** utoipa 的 `ToSchema` derive 按变体名生成值，所以它的命名规则必须和声明的字面量一致：类型上 `#[schema(rename_all = "snake_case")]`，值不是变体名 snake_case 的变体上加 `#[schema(rename = "..")]`。产品按自己的 feature 开关：`#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(rename_all = "snake_case"))]`，例外写 `#[cfg_attr(feature = "openapi", schema(rename = ".."))]`。

```rust
use sea_orm::entity::prelude::*;

aster_forge_macros::str_enum! {
    /// How a remote node is reached.
    #[derive(DeriveValueType)]
    #[sea_orm(value_type = "String", column_type = "String(StringLen::N(16))")]
    #[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(rename_all = "snake_case"))]
    pub enum Transport {
        Http => "http",
        #[cfg_attr(feature = "openapi", schema(rename = "webdav"))]
        WebDav => "webdav",
    }
}
```

字面量仍是值的唯一来源；schema 只是按规则推出同样的值，规则写错（漏了一个 `rename`）不会编译失败。所以产品的 fixture 要断言 schema 的 `enum` 等于 `ALL` 经 `as_str` 的结果（也等于 serde 写出的值）。`aster_forge_macros` 的 `tests/str_enum_value_type.rs`（列：每个值经 `Value` 往返、与 `DeriveActiveEnum` 写法存的字符串和列类型相同、未知字符串被拒绝）和 `tests/str_enum_schema.rs`（schema 的 `enum` 等于声明的值，含一个 `rename` 例外和漏写 `rename` 的反例）是产品可以照抄的模板。serde 的 `alias` 之类一个值多种写法的情况 `str_enum!` 不支持。

## 声明与错误边界

至少需要一个已知变体。`wire_enum!` 的 `Unknown` 是保留名称；两个宏里值重复都会产生编译错误，`str_enum!` 的空字符串值也是编译错误。已知变体元数据用于文档，不支持单变体 cfg 或自定义 Serde 表示；条件开关作用于整个宏调用。生成代码的 derive、类型和函数都用明确的 std/core/serde 路径（`Self::as_str` 而不是方法调用），避免调用方类型、trait 同名或缺少 prelude 导致捕获。

未知字符串不代表可信、可执行或成功。响应体大小限制、协议状态判断、错误呈现及日志脱敏由调用方负责。手动构造 `Unknown("ready".into())` 序列化后再读取会得到已知变体 Ready；无损保证针对 wire 字符串，不保证人为构造的非规范 enum 变体身份。

## 测试要求

- 已知值及未知值的 String/JSON 往返；大小写、空值、Unicode、控制字符及长字符串。
- 拒绝 null、数字、布尔、对象和数组；不静默转换类型。
- 调用方遮蔽 String/From（`wire_enum!`）或 String/FromStr/Display/Result、提供同名 `as_str(&self)` trait 方法、或在 `#[no_implicit_prelude]` 模块里调用（`str_enum!`）时依然可展开且行为不变。
- 重复 wire 值、保留名称和空声明的 compile-fail 测试；`str_enum!` 另有空值的 compile-fail 测试。
- `str_enum!`：每个值经 `as_str` / `Display` / `FromStr` / Serde 往返，其他字符串（大小写、空白、空串）都被拒绝且错误不含输入，非字符串 JSON 也被拒绝；`as_str` 和 `ALL` 在声明模块外按 enum 的可见性可用；用作设置时通过 `aster_forge_config::testing::assert_setting_round_trips`。
- 存储列与 schema 两种写法：`DeriveValueType` 每个值经 `Value` 往返且与 `DeriveActiveEnum` 写法一致、拒绝未知字符串；utoipa derive 的 schema `enum` 等于声明的值（sea-orm、utoipa 是 dev-dependency）。
- 通过消费者测试验证实际协议枚举的已知值与执行策略。

```sh
cargo test -p aster_forge_macros --locked
cargo clippy -p aster_forge_macros --all-targets --locked -- -D warnings
```

## 参考项目

AsterACME 是首个本地消费者：core 声明资源状态，上层声明 challenge wire 类型；方法选择和状态机仍由 AsterACME 实现。尚无生产部署验收记录。
