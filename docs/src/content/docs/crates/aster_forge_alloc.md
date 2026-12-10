---
title: "aster_forge_alloc"
---

> API 参考：[docs.rs/aster_forge_alloc](https://docs.rs/aster_forge_alloc)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_alloc` 提供共享的 allocator 统计能力。产品仍然负责选择 `#[global_allocator]`，Forge 只提供可复用的 tracking allocator 和统一的 `stats()` 读取入口。

## 适用场景

- 在 system allocator 构建中统计当前和峰值分配量。
- 在 jemalloc 构建中读取 jemalloc allocated/resident 统计。
- 给健康检查、metrics updater 或诊断接口提供统一内存数据。

不适合放在这里的内容：

- 产品级内存告警阈值。
- Prometheus metric 名称。
- 诊断 API 的响应结构。

## Cargo feature

```toml
[dependencies]
aster_forge_alloc = { git = "https://github.com/AsterCommunity/AsterForge" }
```

可选 feature：

- `jemalloc`：启用 jemalloc 构建路径，但不读取 stats。
- `jemalloc-stats`：启用 jemalloc stats 读取，包含 `jemalloc`。

默认 feature 为空，走 system allocator tracking API。

## system allocator 接入

产品侧选择全局 allocator：

```rust
#[global_allocator]
static GLOBAL: aster_forge_alloc::TrackingAlloc = aster_forge_alloc::TrackingAlloc;
```

然后通过统一入口读取：

```rust
let stats = aster_forge_alloc::stats();
// system allocator: allocated_bytes 和 peak_bytes 有值，resident_bytes 是 None
let allocated = stats.allocated_bytes;
let peak = stats.peak_bytes;
```

`stats()` 返回 `AllocStats { allocated_bytes, peak_bytes, resident_bytes }`，单位都是字节，类型都是 `Option<u64>`。哪个字段有值只取决于构建选的 allocator，见下表；调用方按字段名读，不会把 resident 当成 peak。

| 构建 | `allocated_bytes` | `peak_bytes` | `resident_bytes` |
| --- | --- | --- | --- |
| system allocator + `TrackingAlloc` | 有 | 有 | `None` |
| `jemalloc-stats` | jemalloc `stats.allocated` | `None` | jemalloc `stats.resident` |
| 只开 `jemalloc` | `None` | `None` | `None` |

这组值适合展示为近似运行时诊断，不适合作为精确计费或资源限制依据。

## jemalloc 接入

启用 `jemalloc-stats` 后：

```toml
aster_forge_alloc = { git = "https://github.com/AsterCommunity/AsterForge", features = ["jemalloc-stats"] }
```

`stats()` 的 `allocated_bytes` 和 `resident_bytes` 有值，`peak_bytes` 是 `None`（jemalloc 不记录峰值）。某项读取失败时该字段是 `None`。

`stats()` 每次调用先刷新 jemalloc 的 stats epoch。刷新失败时继续读取（数值可能过期），并按边沿记录：第一次失败记 `WARN`，之后重复失败记 `DEBUG`，恢复后的第一次成功记 `INFO`；指标抓取频繁调用 `stats()`，所以持续故障只产生一条警告。

如果只启用 `jemalloc` 而不启用 `jemalloc-stats`，`stats()` 的三个字段都是 `None`。这是刻意设计，避免在不需要 stats 的构建里强行依赖 jemalloc ctl；`None` 而不是 0，调用方不会把"没读"展示成"零占用"。

## 接入边界

产品仓库应该自己决定：

- 是否使用 jemalloc。
- 是否把 stats 注册到 metrics。
- stats 读取失败时是否降级、告警或忽略。
- 是否暴露给管理员 API。

Forge 不做这些产品决策。

## 测试要求

- system allocator 构建中 `stats()` 返回非负数。
- jemalloc 无 stats feature 时调用方能接受 `(0.0, 0.0)`。
- 如果产品把 stats 接到 metrics updater，需要测试 updater 不会因为读取失败中断。

## 参考项目

- AsterDrive：可对照 developer docs 中 jemalloc profiling 的诊断思路。
- AsterYggdrasil：适合参考轻量服务如何把内存信息接入健康或指标层。
