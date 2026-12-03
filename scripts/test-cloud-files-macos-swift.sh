#!/usr/bin/env bash
# The macOS File Provider Swift shell tests, the fixture host and the memory example: the
# `swift` test set of aster_forge_cloud_files_macos_bridge's crate test plan (RFC 0002).
set -euo pipefail

scratch=${RUNNER_TEMP:-$(mktemp -d)}
swift test \
    --disable-sandbox \
    --package-path crates/aster_forge_cloud_files/macos_bridge/swift \
    --scratch-path "$scratch/aster-forge-macos-shell"
cmake \
    -S crates/aster_forge_cloud_files/macos_bridge/swift-fixture \
    -B "$scratch/aster-forge-macos-fixture" \
    -G Xcode \
    -DASTER_FORGE_CODE_SIGNING_ALLOWED=NO
cmake \
    --build "$scratch/aster-forge-macos-fixture" \
    --config Debug \
    --target \
        AsterForgeCloudFilesFixtureHost \
        AsterForgeCloudFilesMacosMemoryCloudDrive
ctest \
    --test-dir "$scratch/aster-forge-macos-fixture" \
    -C Debug \
    --output-on-failure
