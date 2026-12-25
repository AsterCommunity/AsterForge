# Before you continue

Thank you for contributing to AsterForge.

**Required reading:** Before writing or changing code, follow the organization's [agent-guidelines](https://github.com/AsterCommunity/agent-guidelines) (`engineering-standards.md` first, along with the applicable rules). Pull requests that do not follow those requirements are not eligible to merge.

## Project status

AsterForge is pre-1.0: breaking changes are expected between releases and are listed in `CHANGELOG.md` with migration notes, and crates are versioned and published individually. Pull requests are reviewed on a best-effort basis with uneven maintainer availability; there is no guaranteed response or merge time.

## What helps a pull request land

- Read [AGENTS.md](https://github.com/AsterCommunity/AsterForge/blob/master/AGENTS.md) first, and keep the change inside Forge's boundary: product-neutral mechanisms and shared runtime primitives, not product business logic.
- Open an issue first for a new mechanism or public API change so the boundary and API shape can be agreed; name the real product call sites that need it.
- Target `master`, keep the change focused, and fill in the pull request template's design, invariant, adoption-cost and validation sections, including a mutation check for each new rule.
- Run the validation the change needs (`cargo check`, tests, formatting, repository contract scripts and the docs build where relevant), and report what you ran and what you did not.
- Do not report vulnerabilities in public issues or pull requests; use the private channels in [SECURITY.md](https://github.com/AsterCommunity/AsterForge/blob/master/SECURITY.md).

AI-assisted work is allowed under the [AI-assistance policy](https://github.com/AsterCommunity/AsterForge/blob/master/.github/ai-policy.md), but you remain accountable for understanding and verifying every change. Commits must not carry AI attribution (`Co-Authored-By` naming an AI tool, `Generated with`, or bot emoji); the automation will request changes until they are removed.
