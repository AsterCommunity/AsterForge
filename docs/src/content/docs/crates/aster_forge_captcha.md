---
title: "aster_forge_captcha"
---

> API 参考：[docs.rs/aster_forge_captcha](https://docs.rs/aster_forge_captcha)。docs.rs 按已发布版本生成，启用的 feature 见该 crate 的 `[package.metadata.docs.rs]`。

`aster_forge_captcha` 提供 captcha 提供方驱动：服务端渲染的图片挑战（`image`）和客户端 widget token 校验（`turnstile`），即内核驱动的两种提供方形态。它不拥有缓存、时钟、表或策略：挑战内核在 `aster_forge_auth` 的 `captcha` feature（`aster_forge_auth::captcha`）里，建在这些驱动之上。

## 适用场景

- 服务端生成的图片验证码（`ImageProvider`，`captcha-rs`，JPEG data URI）。
- Cloudflare Turnstile 的 widget token 校验（`TurnstileProvider`，siteverify）。
- 产品自己实现 `ImageChallengeProvider` 或 `TokenVerifier` 接入其他提供方。

不适合放在这里的内容：

- 挑战状态、尝试预算、每流程开关、公共策略投影或预览（在内核里）。
- HTTP 路由、DTO、前端 widget、文案。
- 密钥存储与封存、审计、指标。

## Cargo feature

默认 feature：无。可选：

- `image`：`providers::image::ImageProvider` 与 `ImageOptions`（`CaptchaRenderPreset`、`CaptchaLength`）。
- `turnstile`：`providers::turnstile::{TurnstileProvider, TurnstileConfig}`（内部按 `config`/`siteverify`/`reply` 拆分）。

```toml
aster_forge_captcha = { git = "https://github.com/AsterCommunity/AsterForge", features = ["image"] }
```

crate 不选择 TLS 后端：`turnstile` 在构造时调用 `aster_forge_http::require_tls`，注入的
`HttpClient` 按原样使用。

## 核心类型

- `CaptchaProvider`：`Image(Arc<dyn ImageChallengeProvider>)` 或 `Token(Arc<dyn TokenVerifier>)`；`kind()`、`presentation()`。
- `CaptchaPresentation`：`Image` 或 `Widget { kind, site_key }`。
- `ImageOptions { preset: CaptchaRenderPreset, length: CaptchaLength }`：三档预设（readable / balanced / hardened）对应固定的渲染参数；长度 4–8。
- `IssuedImage`：`answer()`、`data_uri()`、`mime()`（`image/jpeg`）；`Debug` 隐藏答案。
- `TurnstileConfig { site_key, secret_key, http_client }`；`TurnstileProvider::new` 校验键值、检查 TLS、必要时建默认客户端（10 秒超时、crate User-Agent）。
- `Verdict::{Accepted, Rejected}`；`CaptchaProviderError` 与 `CaptchaFieldProblem`。

## 错误边界

`CaptchaProviderError` 的 `Display` 是固定文本，不包含 token、secret、provider 回复或 URL：
`InvalidInput`、`Tls`、`HttpClient`、`Render`、`HttpStatus`、`ResponseTooLarge`、`InvalidResponse`、
`Transport`、`ProviderRefused`（Turnstile `error-codes` 的提供方侧失败，带 `CaptchaRefusalReason`）。`Debug` 隐藏 secret 与 token。产品把驱动错误映射到自己的错误类型；内核把它们归为 `CaptchaError::Unavailable`。

## 测试要求

- `image`：JPEG data URI、请求的长度与共享字符集、每档预设与长度都能渲染、`Debug` 隐藏答案。
- `turnstile`：固定 TLS mock 上的接受、拒绝、非 2xx、非法 JSON、超长回复、传输失败；请求表单的
  `secret`/`response`/`remoteip` 字段；`error-codes` 提供方侧失败归为 `ProviderRefused`；键值校验
  （空、内部空白、首尾空白）；`Debug` 隐藏 secret。
- `uv run scripts/ci/crate-test-plan.py --run aster_forge_captcha`；feature 消费方的隔离由 `scripts/test-http-crypto-features.py` 检查。
