---
title: "RFC"
---

RFC 记录影响多个 crate 的设计决定：crate 边界、依赖方向、跨 crate 的约定。单个 crate 内部的设计写在该 crate 的页面或 AGENTS.md 中，不需要 RFC。

## 流程

1. 开一个跟踪 issue，标题为 `RFC NNNN: <标题>`。
2. 在 `docs/src/content/docs/rfcs/` 下新增 `NNNN-<slug>.md`，英文版放在 `docs/src/content/docs/en/rfcs/`。编号顺序递增，不重复使用。
3. 文档顶部的元数据表写明状态：`草案` → `已接受` → `已实施`，或者 `已撤回`、`已取代（RFC MMMM）`。
4. 维护者批准后，状态改为 `已接受`，实施进度在跟踪 issue 中逐项勾选。

## 列表

| 编号 | 标题 | 状态 | 跟踪 issue |
| --- | --- | --- | --- |
| [0001](./0001-crate-layers-and-domain-owned-tables/) | Crate 分层与领域自有表 | 已接受 | [#178](https://github.com/AsterCommunity/AsterForge/issues/178) |
| [0002](./0002-crate-test-plans/) | 在 Cargo 元数据中声明 crate 的测试计划 | 已接受 | [#195](https://github.com/AsterCommunity/AsterForge/issues/195) |
| [0003](./0003-tls-backends-and-crypto-provider/) | TLS 后端与 rustls 加密实现 | 已接受 | [#248](https://github.com/AsterCommunity/AsterForge/issues/248) |
| [0004](./0004-public-paths-and-module-layout/) | 每个公开项只有一条公开路径，模块文件与模块树一致 | 已实施 | [#561](https://github.com/AsterCommunity/AsterForge/issues/561) |
