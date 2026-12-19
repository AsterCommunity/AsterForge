# Security Policy

Thank you for helping keep AsterForge and its users safe. AsterForge is a Rust library workspace — the shared account and authentication kernel and the mechanisms AsterCommunity products build on — so security reports are most useful when they name the crate and revision, the consumer product involved, and the practical impact.

## Supported Versions

AsterForge has not published a tagged release yet. Consumers track `master` by git revision, and security fixes land on `master`.

| Version or branch | Security support |
| --- | --- |
| `master` | Supported for current development; fix target for every vulnerability |
| Pinned revisions in consumer products | Supported — fixes are picked up by bumping the pin |
| Older revisions | Best effort only; bumping the pin is recommended |

Once crates.io releases begin, support follows the latest tagged release line and advisories will name the patched crate versions.

## Reporting a Vulnerability

Please do not report security vulnerabilities through public GitHub issues, pull requests, discussions, or review comments.

Use one of these private channels instead:

- GitHub Private Vulnerability Reporting, if it is available for this repository
- Email: `report@astercosm.com` with a subject starting with `[AsterForge Security]`

Include as much of the following as you reasonably can:

- the crate(s) involved and the revision you reviewed, and the consumer product and its version or commit, if known
- the affected component or public API, if known
- clear reproduction steps or a minimal proof of concept
- expected impact, such as authentication bypass, privilege escalation, session or link misuse, cross-tenant access, sealed-secret exposure, injection, or denial of service
- relevant logs, request or transaction traces, or stack traces
- whether the issue is already public or has been reported elsewhere

Do not include real user data, production secrets, access tokens, private keys, or database dumps. Redact sensitive values before sending logs or examples.

## Response Expectations

Maintainers aim to:

- acknowledge a report within 5 business days
- provide an initial triage result within 14 business days when enough information is available
- keep the reporter updated when a fix is being prepared
- coordinate disclosure timing before publishing details

These are targets, not service-level guarantees. Small self-hosted projects can have uneven maintainer availability, but actionable private reports will be handled in good faith.

## Disclosure Process

The usual process is:

1. The reporter sends a private report.
2. Maintainers confirm whether the behavior is a security issue.
3. Maintainers prepare and test a fix.
4. A fixed master revision, advisory, or mitigation note is published, and consumer products pick it up through their pin bump.
5. Public details can be discussed after users have had a reasonable chance to upgrade or apply mitigations.

Please do not publish exploit details, working proof-of-concept code, or broad scanning instructions before a fix or mitigation is available.

## Scope

Security reports are in scope when they affect the crates themselves, including:

- the account kernel: account lifecycle, browser and bearer sessions, credential verification, MFA, cooldown and backoff, the emailed links (activation, password reset, email change) and their binding, administrator changes and prove/unprove standing transitions
- authorization primitives: administrator-actor rules, scopes and permission checks, multi-tenancy and table isolation in the adoption model (`aster_forge_` prefixed tables)
- secret handling: the master key, sealed secrets, generated secret files and their permissions, config value parsing, storage, and refusal of published sample values
- the task queue and its lane locks, transaction handling in `aster_forge_db`, the mail outbox and its delivery worker
- HTTP middleware: rate limiting, security headers, authentication extraction
- the protocol implementations Forge owns: JWT, OIDC, WebAuthn, and password hashing, and the TLS stack usage through the workspace rustls/aws-lc-rs policy
- SQL injection, path handling, deserialization, or unsafe dependency usage that is exploitable in the crates
- sensitive information disclosure through errors, logs, audit records, or metrics that is reachable in the crates themselves

The following are usually out of scope unless they demonstrate a concrete exploit against the crates:

- integration mistakes in a consuming product — report those to the product repository; a product misusing a Forge API is a product issue
- deployment concerns controlled entirely by the operator, such as reverse-proxy TLS settings, upload limits, or environment permissions
- reports requiring administrator access where the administrator is only able to perform intended administrative actions
- generic dependency CVEs with no reachable or practical impact in the crates
- denial-of-service reports based only on unrealistic traffic volume or resource exhaustion without a specific application flaw
- social engineering, phishing, or attacks against third-party services not controlled by the project

## Research Rules

When testing AsterForge:

- test only systems you own or where you have explicit permission
- prefer a disposable product deployment or test build over shared infrastructure
- keep proof-of-concept payloads minimal and non-destructive
- do not exfiltrate, publish, or reuse credentials, tokens, or sealed data discovered during testing
- stop testing and report privately if you discover access to data or capabilities outside your authorization

Good-faith research that follows this policy helps the project. Activity that harms users, damages systems, or exposes private data is not acceptable.

## Security Advisories

Published security advisories are listed at [GitHub Security Advisories](https://github.com/AsterCommunity/AsterForge/security/advisories).

The same advisories are mirrored, with OSV records for tooling, in the central [AsterCommunity security advisories](https://github.com/AsterCommunity/security-advisories) repository.

## Security Updates

Security fixes land on `master`. Products that consume Forge pick them up by bumping the pinned revision in their workspace `Cargo.toml`; release notes and advisories name the fixed revision. Once crates.io releases begin, updates arrive as normal releases and advisories name the patched crate versions.

Operators of deployed products should also follow the consuming product's own security policy for deployment-side guidance.
