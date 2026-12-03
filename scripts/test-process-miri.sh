#!/usr/bin/env bash
# Miri over aster_forge_process's library tests: the `miri` test set of its crate test plan
# (RFC 0002). Native process fixtures and platform FFI stay in the `platform` set. A zero-test
# success must never masquerade as Miri validation.
set -euo pipefail

toolchain=${RUSTUP_TOOLCHAIN:-nightly}
rustup component add --toolchain "$toolchain" miri rust-src
log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo +"$toolchain" miri test --locked -p aster_forge_process --lib | tee "$log"
grep -Eq '^test result: ok\. [1-9][0-9]* passed;' "$log"
