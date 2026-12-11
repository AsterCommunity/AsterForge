#!/bin/sh
# Cargo's rustdoc (RUSTDOC) for the doctest steps of crate-test-plan.py (#678).
#
# A release rustdoc does not check the error code written after `compile_fail,`; only a nightly
# build does, and a release one passes such a doctest on any compile error. RUSTC_BOOTSTRAP naming
# the documented crate (its library name) makes this rustdoc a nightly build for that crate alone,
# so the pinned
# toolchain checks the codes. It is set here and not on the cargo command: build scripts that
# watch RUSTC_BOOTSTRAP (proc-macro2, anyhow, ...) would rebuild the whole dependency graph.
set -eu
: "${ASTER_FORGE_DOCTEST_CRATE:?crate-test-plan.py names the crate whose doctests run}"
RUSTC_BOOTSTRAP=$ASTER_FORGE_DOCTEST_CRATE exec rustdoc "$@"
