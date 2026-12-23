---
title: "aster_forge_config_macros"
---

> API 参考：[docs.rs/aster_forge_config_macros](https://docs.rs/aster_forge_config_macros)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_config_macros` 是 `aster_forge_config` 的实现 crate：提供 `#[derive(ValidateConfig)]` 过程宏，为配置结构生成 `aster_forge_config::ValidatableConfig` 的实现。产品只依赖 `aster_forge_config`，经它的重导出 `aster_forge_config::ValidateConfig` 使用，不直接依赖本 crate。

## 生成什么

derive 只接受具名结构体，为它生成唯一一份 `impl ValidatableConfig`：

- `validate()` 按字段声明顺序依次调用每个字段的 `ValidatableConfig::validate()`；字段类型没有实现该 trait 时在编译期报错（E0277），泛型字段逐字段加上同一约束，泛型参数保持不变。
- 若结构体标了 `#[validate_config(cross_section = path::to::rules)]`，所有字段通过后调用这个跨段规则（`fn(&Self) -> aster_forge_config::Result<()>`）。不写这个属性就没有跨段规则。

```rust
#[derive(aster_forge_config::ValidateConfig, serde::Deserialize)]
#[validate_config(cross_section = AppConfig::cross_section)]
struct AppConfig {
    database: aster_forge_db::DatabaseConfigInput,
    logging: aster_forge_logging::LoggingConfig,
}

impl AppConfig {
    /// 跨段规则；所有字段校验通过后才运行。
    fn cross_section(&self) -> aster_forge_config::Result<()> {
        Ok(())
    }
}
```

`#[validate_config]` 是 derive 的 helper 属性：只能出现在派生 `ValidateConfig` 的结构体上。

## 约束

- 只支持具名结构体；元组结构体、单元结构体、枚举和 union 在 derive 时报错，错误只指向类型名，不读输入值。
- `#[validate_config]` 只认 `cross_section = path::to::rules`；其他键、重复的 `cross_section` 与非路径值都是编译错误。
- 生成的代码经 `proc-macro-crate` 找到调用方依赖里的 `aster_forge_config`（产品重命名依赖时随之解析），不依赖调用方的局部名称。
- 同时手写 `impl ValidatableConfig` 会与生成的实现冲突（E0119）：derive 就是这个结构唯一的 `validate()`，既不会漏掉字段校验，也不会重复跑两遍。

本 crate 不定义配置段、不解析 TOML、不执行产品规则；字段校验与跨段规则仍由字段类型和产品自己的函数负责。配置段校验契约见 [aster_forge_config](/crates/aster_forge_config/)。

## 接入方式

产品通过 `aster_forge_config` 重导出的名字使用，不直接依赖本 crate：

```rust
use aster_forge_config::{ValidatableConfig, ValidateConfig};
```

`aster_forge_config` 自身的 feature 决定哪些 Forge 配置段实现了 `ValidatableConfig`（例如 `db` 打开 `aster_forge_db::DatabaseConfigInput` 的校验）；本 crate 没有 feature。

## 测试要求

本 crate 没有独立测试 target；它的行为由 `aster_forge_config` 的测试覆盖：库文档里的 doctest（含 E0119 与 E0277 的 `compile_fail`、`db` feature 的成对用例）以及 `tests/validation.rs`（字段校验顺序、跨段规则只在字段全部通过后运行、嵌套结构递归校验、泛型参数保留）。改动生成代码后运行 `aster_forge_config` 的对应测试集与 `cargo test -p aster_forge_config_macros`（编译检查）。
