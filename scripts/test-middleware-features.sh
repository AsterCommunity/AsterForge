#!/usr/bin/env bash
# Dependency isolation the crate test plans (RFC 0002) can't declare yet; the feature
# combinations themselves are [[package.metadata.aster-forge.test]] sets of aster_forge_middleware.
set -euo pipefail

dependency_tree=$(cargo tree --locked -p aster_forge_middleware --no-default-features --features axum,metrics -e normal)
if rg -q 'actix-(web|governor)' <<< "$dependency_tree"; then
    printf 'Axum-only middleware must not depend on Actix\n' >&2
    exit 1
fi
printf 'Axum-only dependency isolation passed\n'
