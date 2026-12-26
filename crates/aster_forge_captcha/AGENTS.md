# AGENTS.md

This file supplements [`../../AGENTS.md`](../../AGENTS.md) and applies only to `aster_forge_captcha`.

## Shape

L1 provider drivers over L0/L1 crates; no tables, no cache, no clock, no policy. The kernel is
`aster_forge_auth`'s `captcha` feature (`aster_forge_auth::captcha`), which re-exports its
bounded settings and builds on these provider types. One domain, so every public item is at the
crate root; the drivers are feature-gated public submodules under `providers`:
`providers::image` and `providers::turnstile`, each a folder with its private submodules (RFC
0004).

## Boundaries

- `aster_forge_captcha` owns `CaptchaProvider` (`Image` or `Token`), the two driver traits, the
  options ([`ImageOptions`], [`CaptchaRenderPreset`], [`CaptchaLength`]), the Turnstile
  configuration, and the typed errors. It never stores challenge state or decides per-flow
  policy.
- The image driver renders on the blocking pool (`tokio::task::spawn_blocking`); the Turnstile
  driver posts `secret`, `response` and optional `remoteip` to the fixed siteverify endpoint and
  reads a bounded reply. The secret never appears in `Debug` or logs.
- No TLS backend is selected here: `turnstile` calls `aster_forge_http::require_tls` at
  construction, and an injected `HttpClient` is used as given.
- No `#[non_exhaustive]` on error enums (R7); adding a variant is a breaking change in the
  CHANGELOG.

## Validation

```bash
cargo test -p aster_forge_captcha --all-features
cargo clippy -p aster_forge_captcha --all-targets --all-features -- -D warnings
uv run scripts/ci/crate-test-plan.py --check
```
