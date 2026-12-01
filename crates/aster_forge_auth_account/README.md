# aster_forge_auth_account

Account flow kernels on top of Forge's auth primitives.

`aster_forge_auth` holds the primitives (login backoff, credential verification, MFA) and stays
free of database code; `aster_forge_db` holds the verification-token and cooldown store. This
crate composes them into the account flows Aster products share: registration activation,
password reset, email change and email sign-in codes. It owns the ordering, uniform responses,
deferral, cooldowns, tokens and the email ownership rule; the product supplies its accounts and
mail through `AccountPorts`.

Part of [AsterForge](https://github.com/AsterCommunity/AsterForge), the product-neutral shared runtime foundation for Aster services.

## Installation

```toml
[dependencies]
aster_forge_auth_account = { git = "https://github.com/AsterCommunity/AsterForge" }
```

## Features

Default features: `aws-lc-rs`.

Select exactly one JWT backend for `aster_forge_auth`: `aws-lc-rs` (default) or `rust-crypto`
(`default-features = false, features = ["rust-crypto"]`).

## Documentation

See [`docs/crates/aster_forge_auth_account.md`](https://forge.docs.astercosm.com/crates/aster_forge_auth_account).
