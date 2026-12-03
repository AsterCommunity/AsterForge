#!/usr/bin/env bash
# Miri for one Cloud Files package: the `miri` test set of each Cloud Files crate test plan
# (RFC 0002), on the pinned nightly the plan names.
#   test-cloud-files-miri.sh <package>
set -euo pipefail

package=$1
toolchain=${RUSTUP_TOOLCHAIN:-nightly-2026-04-12}
rustup component add --toolchain "$toolchain" miri rust-src
test_args=()
export MIRIFLAGS=-Zmiri-strict-provenance
if [[ "$package" == aster_forge_cloud_files_core ]]; then
    export MIRIFLAGS=''
elif [[ "$package" == aster_forge_cloud_files_linux ]]; then
    # Durable filesystem contracts need isolation disabled. The exhaustive memory
    # example exceeds the bounded Miri budget and stays in the native Linux job.
    export MIRIFLAGS='-Zmiri-strict-provenance -Zmiri-disable-isolation'
    test_args=(--lib --test backend_contract --test create_contract --test engine_contract --test value_contract --test writeback_contract)
fi
cargo +"$toolchain" miri test --locked -p "$package" ${test_args[@]+"${test_args[@]}"}
