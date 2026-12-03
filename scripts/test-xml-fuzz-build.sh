#!/usr/bin/env bash
# Builds the XML fuzz harness, a standalone workspace that needs nightly: the `fuzz-build`
# test set of aster_forge_xml's crate test plan (RFC 0002).
set -euo pipefail

cargo +"${RUSTUP_TOOLCHAIN:-nightly}" build --manifest-path crates/aster_forge_xml/fuzz/Cargo.toml --bins
