#!/usr/bin/env bash
# aster_forge_mail requires a TLS backend (#163): it builds and tests with `native-tls` instead of
# the default `rustls`, and refuses to compile without either, naming both features.
set -euo pipefail

cargo test --locked -p aster_forge_mail --no-default-features --features native-tls --all-targets

log=$(mktemp)
trap 'rm -f "$log"' EXIT
if cargo check --locked -p aster_forge_mail --no-default-features > "$log" 2>&1; then
    echo "aster_forge_mail unexpectedly compiled without a TLS backend" >&2
    exit 1
fi
if ! grep -q 'aster_forge_mail needs a TLS backend: enable the `rustls` (default) or `native-tls` feature' "$log"; then
    echo "aster_forge_mail failed without a TLS backend, but not with the expected diagnostic:" >&2
    cat "$log" >&2
    exit 1
fi
echo "PASS aster_forge_mail: native-tls builds; no TLS backend is refused"
