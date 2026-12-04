---
title: "aster_forge_tls"
---

> API 参考：[docs.rs/aster_forge_tls](https://docs.rs/aster_forge_tls)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_tls` 是 L0 crate，只负责两件事（[RFC 0003](../../rfcs/0003-tls-backends-and-crypto-provider/)，#166）：

- **全产品唯一的 rustls 加密 provider**：feature `aws-lc-rs` 或 `ring`，二者互斥，同时开启是编译错误。
- **共享错误 `TlsNotCompiled`**：配置要求 TLS（`rediss://`、SMTP 的 TLS 模式、数据库 `sslmode=require` 等），但对应 crate 编译时没有 TLS 后端。各 crate 只用一个变体包装它（`Tls(#[source] TlsNotCompiled)`，固定的 Display）。

它不选 TLS 后端。后端由各驱动 crate（`aster_forge_http`、`aster_forge_mail`、`aster_forge_db`、`aster_forge_redis`）在编译期各自选择：`rustls-aws-lc-rs`、`rustls-ring`、`native-tls` 三选一，默认 `rustls-aws-lc-rs`。不同驱动 crate 可以选不同后端（例如数据库和 HTTP 用 rustls、邮件用 native-tls）。

## 为什么 provider 必须全产品唯一

依赖图里只有一个 `rustls` crate，而 rustls 只有在恰好编译了一个 provider 时才能推出进程默认 provider。redis-rs 用 `rustls::ClientConfig::builder()`，依赖这个默认；reqwest 在 `rustls-no-provider`（`rustls-ring` 用的就是它）下没有进程默认会直接 panic。所以每个驱动 crate 的 `rustls-aws-lc-rs` 同时开启这里的 `aws-lc-rs`，`rustls-ring` 开启 `ring`；`native-tls` 不碰这里。无论经由哪条路径，两个 provider 都会在这个 crate 相遇并编译失败。这里的 feature 也会打开 `rustls` 自己对应的 provider feature，保证 rustls 里只有这一个。

**推荐 aws-lc-rs**，它也是各驱动 crate 的默认、AsterCommunity 的产品都用它。ring 为兼容其他使用 Forge 的项目而保留（例如没有 C 工具链的构建环境）。

## 进程默认 provider：只由 feature 决定，运行时不安装

rustls 在恰好编译了一个 provider 时，会按 feature 推出进程默认 provider（`crypto/mod.rs:245-267`）。依赖它的驱动路径（redis-rs，以及 `rustls-ring` 下的 reqwest）因此不需要任何人在运行时安装：redis-rs 走 `rustls::ClientConfig::builder()`；reqwest 只读**已安装**的默认（reqwest-0.13.5 `client.rs:721`），没有就 panic（`:2499`），所以 `aster_forge_http` 在 `rustls-ring` 下构造客户端前先调用一次 `rustls::ClientConfig::builder()`，让 rustls 走同一条按 feature 推导的路径。Forge 不选、也不安装 provider，产品启动时什么都不用调用。

- 两个驱动 crate 经由 Forge 的 feature 选了不同 provider 时，在这个 crate 的 `compile_error!` 处编译失败。
- 产品或第三方依赖直接给 rustls 打开另一个 provider 时，同样编译失败：那样 rustls 推不出默认，redis-rs 和 reqwest 会在运行时 panic。这个 crate 有一个编译期探针：rustls 的 `crypto::aws_lc_rs`、`crypto::ring` 模块只在对应 feature 开启时存在，而 feature 在整个依赖图上合并；探针用两个 glob import 引入另一个 provider 的名字，rustls 也有这个模块时名字二义，报 `error[E0659]: `ring` is ambiguous`（或 `aws_lc_rs`）。报错处的注释给出排查命令 `cargo tree -e features -i rustls`。
- 探针依赖 rustls 的公开模块名，`rustls_names_*` 测试把它们钉住：rustls 升级改了名字时测试失败，而不是探针悄悄失效（代码里的 `FIXME(TLS)` 写明了移除条件）。
- rustls 的 `custom-provider` feature 会关掉按 feature 推导，**不支持**。

## 中间 crate 不做选择

除驱动 crate 外，任何 crate（external_auth、metrics、cache、events、config、audit 等）都不得开启驱动 crate 的 TLS feature，也不得开启这里的 provider feature。它们依赖驱动 crate 时一律 `default-features = false`，否则驱动 crate 的默认 `rustls-aws-lc-rs` 会经由它们被开启。`scripts/ci/check-db-tls-selection.py` 在 CI 里检查这一点。

## 测试

- 每个 provider 单独开启时测试通过，两者同时开启编译失败（crate 测试计划里的 `providers-both-rejected`）。`nothing_installs_a_provider` 在新进程里确认构造 rustls 客户端前没有进程默认、之后有；没有人安装 provider 时 rustls 客户端照常工作，另由 `aster_forge_http` 的 `no_provider_install` 测试和 `aster_forge_redis` 的 `rediss://` 握手测试覆盖。
- `mixed-provider-consumers`：`scripts/test-http-crypto-features.py` 的独立消费者，经 Forge feature 选两个 provider 时报 `compile_error!`，经第三方依赖直接给 rustls 开另一个 provider 时报 E0659（两个方向各一例）。
- `scripts/test-http-crypto-features.py`：两个驱动 crate 选了不同 provider 的独立消费者编译失败；`aster_forge_http` 默认构建的普通依赖树里没有 ring（`cargo tree -e normal --target all -i ring` 为空）。
