# aster_forge_macros

## 边界

- 只放产品无关的声明式代码生成机制。ACME 状态、验证方式及所有执行策略留在消费者仓库。
- `wire_enum!`（开放集合，保留未知值）和 `str_enum!`（封闭集合，拒绝未知值，#519）都是 macro_rules 宏，不是 proc-macro；两者声明语法相同，不再加第三个字符串枚举宏。无生产依赖，不引入运行时或框架。
- 生成代码必须使用明确的 std/core/serde 路径，避免捕获调用方局部类型。
- `str_enum!` 的 `Serialize` 用 derive，每个变体 `#[serde(rename = $value)]`（#524，47 于 2026-12-09 定），utoipa 的 derive 由此读到值；`Deserialize` 手写，只收字符串、经 `FromStr`（错误不含输入，不收 map 形式）。不加 Cargo feature（跨 crate 统一后不可加性）。调用方的 `#[serde(..)]`（含 `cfg_attr` 里的）由 `__str_enum_attribute!` 编译期拒绝，不要放开。`$value` 和属性用 `tt` 捕获：`literal`/`meta` 片段会被包进不可见分组，utoipa 的 derive 看不到 rename。`wire_enum!` 保持手写 serde（开放集合要保留未知字符串）。存储列和 API schema 不进宏：产品在 `str_enum!` 里写 sea-orm 的 `DeriveValueType`（`value_type = "String"`）和 `#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]`；不要给宏加 sea-orm/utoipa 依赖。`tests/str_enum_value_type.rs` 和 `tests/str_enum_schema.rs` 是产品 fixture 的模板，保持可照抄。
- `wire_enum!` 保留未知 wire 字符串，严格区分大小写；不得将未知值默认为成功或某个已知变体。`str_enum!` 拒绝未知值，错误不含输入。
- 依赖由根 workspace 管理；入口先写 `//!` 文档，再写非测试 panic/unwrap 等 lint。
- 枚举分支使用穷尽 match。修改展开代码时更新 README 和 docs/src/content/docs/crates/aster_forge_macros.md。

## 验证

- 运行 `cargo test -p aster_forge_macros --locked`，包括 doctest 和 compile-fail 示例。
- 运行 `cargo clippy -p aster_forge_macros --all-targets --locked -- -D warnings`。
- 覆盖已知及未知值、非字符串、特殊字符、大小写、调用方名称遮蔽和无效声明。
- 消费者的协议状态和验证策略须由消费者自己的测试验证。
