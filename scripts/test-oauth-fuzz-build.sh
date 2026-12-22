#!/usr/bin/env bash
# Builds the OAuth/OIDC parser fuzz harness. It is the `fuzz-build` test set in RFC 0002.
set -euo pipefail

cargo +"${RUSTUP_TOOLCHAIN:-nightly}" build --manifest-path crates/aster_forge_oauth/fuzz/Cargo.toml --bins
