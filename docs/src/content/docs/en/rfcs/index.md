---
title: "RFCs"
---

RFCs record design decisions that affect more than one crate: crate boundaries, dependency direction, and conventions shared across crates. A design that stays inside one crate belongs on that crate's page or in its AGENTS.md and needs no RFC.

## Process

1. Open a tracking issue titled `RFC NNNN: <title>`.
2. Add `NNNN-<slug>.md` under `docs/src/content/docs/rfcs/` (Chinese), with the English version under `docs/src/content/docs/en/rfcs/`. Numbers increase and are never reused.
3. The metadata table at the top states the status: `Draft` → `Accepted` → `Implemented`, or `Withdrawn` / `Superseded by RFC MMMM`.
4. When the maintainer approves an RFC, its status becomes `Accepted`, and implementation progress is tracked with the checklist in the tracking issue.

## Index

| Number | Title | Status | Tracking issue |
| --- | --- | --- | --- |
| [0001](./0001-crate-layers-and-domain-owned-tables/) | Crate layers and domain-owned tables | Accepted | [#178](https://github.com/AsterCommunity/AsterForge/issues/178) |
| [0002](./0002-crate-test-plans/) | Crate test plans declared in Cargo metadata | Accepted | [#195](https://github.com/AsterCommunity/AsterForge/issues/195) |
| [0003](./0003-tls-backends-and-crypto-provider/) | TLS backends and the rustls crypto provider | Accepted | [#248](https://github.com/AsterCommunity/AsterForge/issues/248) |
| [0004](./0004-public-paths-and-module-layout/) | One public path per item, and module files that match the module tree | Implemented | [#561](https://github.com/AsterCommunity/AsterForge/issues/561) |
