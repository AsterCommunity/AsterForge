#!/usr/bin/env bash
# Dependency isolation the crate test plans (RFC 0002) can't declare yet; the feature
# combinations themselves are [[package.metadata.aster-forge.test]] sets of each crate.
#   test-metrics-features.sh [aster_forge_metrics|aster_forge_observability]   (default: both)
set -euo pipefail

package=${1:-all}
if [[ $package == all || $package == aster_forge_metrics ]]; then
    metrics_tree=$(cargo tree --locked -p aster_forge_metrics --no-default-features --features otlp -e normal)
    if rg -q '(prometheus|opentelemetry-prometheus) v' <<< "$metrics_tree"; then
        printf 'OTLP-only metrics must not compile a Prometheus exporter\n' >&2
        exit 1
    fi
fi
if [[ $package == all || $package == aster_forge_observability ]]; then
    endpoint_tree=$(cargo tree --locked -p aster_forge_observability --no-default-features --features axum,prometheus -e normal)
    if rg -q 'actix-web v' <<< "$endpoint_tree"; then
        printf 'Axum-only exposition must not compile Actix\n' >&2
        exit 1
    fi
fi
