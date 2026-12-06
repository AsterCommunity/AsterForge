#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd "$(dirname "$0")/.." && pwd)
consumer=$(mktemp -d)
trap 'rm -rf "$consumer"' EXIT
# Windows Cargo needs a native absolute path inside the manifest.
auth_path="$repo_root/crates/aster_forge_auth"
utils_path="$repo_root/crates/aster_forge_utils"
if command -v cygpath >/dev/null; then
    auth_path=$(cygpath -am "$auth_path")
    utils_path=$(cygpath -am "$utils_path")
fi
mkdir -p "$consumer/src"
cp "$repo_root/scripts/fixtures/auth-feature-consumer.rs" "$consumer/src/main.rs"
cat > "$consumer/Cargo.toml" <<EOF
[workspace]
[package]
name = "auth-feature-consumer"
version = "0.0.0"
edition = "2024"
[features]
jwt = ["aster_forge_auth/jwt"]
password = ["aster_forge_auth/password"]
login-backoff = ["aster_forge_auth/login-backoff"]
credentials = ["aster_forge_auth/credentials"]
[dependencies]
aster_forge_auth = { path = "$auth_path", default-features = false }
aster_forge_utils = { path = "$utils_path" }
EOF

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo_root/target}"
cargo generate-lockfile --manifest-path "$consumer/Cargo.toml"

check_consumer() {
    local forbidden=$1 tree
    shift
    cargo run --locked --manifest-path "$consumer/Cargo.toml" "$@"
    tree=$(cargo tree --locked --manifest-path "$consumer/Cargo.toml" -e normal --prefix none "$@")
    if grep -Eq "^($forbidden) v" <<< "$tree"; then
        printf 'Unexpected dependency for %s\n%s\n' "${*:-no features}" "$tree" >&2
        exit 1
    fi
}

check_consumer 'jsonwebtoken|rsa|aws-lc-rs|hmac'
for feature in password login-backoff credentials; do
    check_consumer 'jsonwebtoken|rsa|aws-lc-rs|hmac' --features "$feature"
done
check_consumer 'jsonwebtoken|rsa|aws-lc-rs' --features jwt
check_consumer 'jsonwebtoken|rsa|aws-lc-rs' --features jwt,credentials
