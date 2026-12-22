---
title: "aster_forge_tls"
---

> API 参考：[docs.rs/aster_forge_tls](https://docs.rs/aster_forge_tls)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_tls` 是 L0 crate，只负责两件事（[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/)，#166）：

- **全产品唯一的 rustls 加密 provider**：feature `aws-lc-rs`。Forge 只支持这一个 provider；ring 已于 2026-12-08 移除（rustls 0.23.48 因 ring 不支持后量子密钥交换弃用了它的 ring provider，见 RFC 0003 的修订记录）。
- **共享错误 `TlsNotCompiled`**：配置要求 TLS（`rediss://`、SMTP 的 TLS 模式、数据库 `sslmode=require` 等），但对应 crate 编译时没有 TLS 后端。各 crate 只用一个变体包装它（`Tls(#[source] TlsNotCompiled)`，固定的 Display）。

它不选 TLS 后端。后端由各驱动 crate（`aster_forge_http`、`aster_forge_mail`、`aster_forge_db`、`aster_forge_redis`）在编译期各自选择：`rustls-aws-lc-rs`、`native-tls` 最多选一个，默认 `rustls-aws-lc-rs`。不同驱动 crate 可以选不同后端（例如数据库和 HTTP 用 rustls、邮件用 native-tls）。

## 为什么 provider 必须全产品唯一

依赖图里只有一个 `rustls` crate，而 rustls 只有在恰好编译了一个 provider 时才能推出进程默认 provider。redis-rs 用 `rustls::ClientConfig::builder()`，依赖这个默认。所以每个驱动 crate 的 `rustls-aws-lc-rs` 同时开启这里的 `aws-lc-rs`，它再打开 `rustls` 自己的 `aws_lc_rs` feature；`native-tls` 不碰这里。

## 进程默认 provider：只由 feature 决定，运行时不安装

rustls 在恰好编译了一个 provider 时，会按 feature 推出进程默认 provider（`crypto/mod.rs:245-267`）。依赖它的驱动路径（redis-rs）因此不需要任何人在运行时安装：redis-rs 走 `rustls::ClientConfig::builder()`。reqwest 在 `rustls` feature 下直接用 aws-lc-rs，不需要进程默认。Forge 不选、也不安装 provider，产品启动时什么都不用调用。

- 产品或第三方依赖直接给 rustls 打开 ring provider 时编译失败：那样 rustls 推不出默认，redis-rs 会在运行时 panic。这个 crate 有一个编译期探针：rustls 的 provider 模块（`rustls::crypto` 下的 `aws_lc_rs`，以及 Forge 不支持的 `ring`）只在对应 feature 开启时存在，而 feature 在整个依赖图上合并；探针用两个 glob import 引入 `ring` 这个名字，rustls 也有这个模块时名字二义，报 `error[E0659]: `ring` is ambiguous`。报错处的注释给出排查命令 `cargo tree -e features -i rustls`。
- 探针依赖 rustls 的公开模块名，`mixed-provider-consumers` 测试集把它钉住：rustls 升级改了名字时这个测试集失败，而不是探针悄悄失效（代码里的 `FIXME(TLS)` 写明了移除条件）。
- rustls 的 `custom-provider` feature 会关掉按 feature 推导，**不支持**。它是 rustls 内部的空开关，不改变公开模块或 API，探针看不见它：产品或任何依赖打开它时构建照常通过，直到第一次 `rustls::ClientConfig::builder()`（redis-rs）在运行时 panic（`Could not automatically determine the process-level CryptoProvider from Rustls crate features`）。发现方法：`cargo tree -e features -i rustls`，输出里出现 `rustls feature "custom-provider"` 就说明有人打开了它，让那个依赖关掉该 feature。它没有编译期拒绝是因为 rustls 目前不给下游可见的查询（#249）；`FIXME(TLS)` 标在探针模块里。

## 中间 crate 不做选择

除驱动 crate 外，任何 crate（external_auth、metrics、cache、events、config、audit 等）都不得开启驱动 crate 的 TLS feature，也不得开启这里的 provider feature。它们依赖驱动 crate 时一律 `default-features = false`，否则驱动 crate 的默认 `rustls-aws-lc-rs` 会经由它们被开启。`scripts/ci/check-db-tls-selection.py` 在 CI 里检查这一点。

## 测试

- `provider-aws-lc-rs`：开启 `aws-lc-rs` 时测试通过。`nothing_installs_a_provider` 在新进程里确认构造 rustls 客户端前没有进程默认、之后有；没有人安装 provider 时 rustls 客户端照常工作，另由 `aster_forge_http` 的 `no_provider_install` 测试和 `aster_forge_redis` 的 `rediss://` 握手测试覆盖。
- `mixed-provider-consumers`：`scripts/test-http-crypto-features.py` 的独立消费者：在 Forge 的 aws-lc-rs 之外经第三方依赖直接给 rustls 开 ring 时报 E0659；另有一个消费者打开 `rustls/custom-provider`，钉住它今天仍能编译、且 `cargo tree` 能报出 `custom-provider`（文档里的发现方法依赖这个 feature 名）。
- `scripts/test-http-crypto-features.py`：各驱动 crate 默认构建的普通依赖树里没有 ring（`cargo tree -e normal --target all -i ring` 为空）。
