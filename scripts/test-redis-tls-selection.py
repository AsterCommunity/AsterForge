#!/usr/bin/env python3
"""The Redis TLS backend is chosen once, on aster_forge_redis, whatever cache, events and config enable.

Builds an isolated consumer (outside the workspace, so workspace feature unification can't hide a
leak) that enables every Redis feature of aster_forge_cache, aster_forge_events and
aster_forge_config, and checks, for each choice on aster_forge_redis:

- `rustls`: redis-rs resolves to tokio-rustls-comp only;
- `native-tls`: tokio-native-tls-comp only;
- none: no TLS integration at all;
- both: the build fails with aster_forge_redis's compile error.

    test-redis-tls-selection.py [<package>]   (the package argument from the crate test plan is ignored)
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parent.parent
ENV = dict(os.environ, CARGO_TARGET_DIR=os.environ.get("CARGO_TARGET_DIR", str(ROOT / "target")))
RUSTLS = "tokio-rustls-comp"
NATIVE = "tokio-native-tls-comp"
CHOICES = {"rustls": ["rustls"], "native-tls": ["native-tls"], "none": [], "both": ["rustls", "native-tls"]}


def consumer(directory: Path) -> Path:
    path = directory / "redis-tls-consumer"
    (path / "src").mkdir(parents=True)
    crate = lambda name: json.dumps(str(ROOT / "crates" / name))  # noqa: E731
    features = "\n".join(f'{name} = {json.dumps([f"aster_forge_redis/{f}" for f in chosen])}' for name, chosen in CHOICES.items())
    (path / "Cargo.toml").write_text(f'''[workspace]
[package]
name = "redis-tls-consumer"
version = "0.0.0"
edition = "2024"
[features]
{features}
[dependencies]
aster_forge_cache = {{ path = {crate("aster_forge_cache")}, default-features = false, features = ["redis", "runtime-component"] }}
aster_forge_events = {{ path = {crate("aster_forge_events")}, features = ["redis"] }}
aster_forge_config = {{ path = {crate("aster_forge_config")}, features = ["redis-pubsub"] }}
aster_forge_redis = {{ path = {crate("aster_forge_redis")}, default-features = false }}
''')
    (path / "src/main.rs").write_text("fn main() {\n    let _ = aster_forge_redis::tls_backend();\n}\n")
    return path


def cargo(path: Path, *args: str) -> subprocess.CompletedProcess:
    command = ["cargo", *args, "--manifest-path", str(path / "Cargo.toml")]
    if os.environ.get("FORGE_FEATURE_TEST_OFFLINE"):
        command.append("--offline")
    return subprocess.run(command, env=ENV, text=True, capture_output=True)


def redis_features(path: Path, choice: str) -> set[str]:
    result = cargo(path, "metadata", "--format-version", "1", "--features", choice)
    if result.returncode:
        raise SystemExit(result.stderr)
    metadata = json.loads(result.stdout)
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    (redis,) = [p for p in metadata["packages"] if p["name"] == "redis"]
    return set(nodes[redis["id"]]["features"])


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="forge-redis-tls-") as directory:
        path = consumer(Path(directory))
        expected = {"rustls": {RUSTLS}, "native-tls": {NATIVE}, "none": set(), "both": {RUSTLS, NATIVE}}
        for choice, want in expected.items():
            got = redis_features(path, choice) & {RUSTLS, NATIVE}
            assert got == want, f"{choice}: redis resolves {sorted(got)}, expected {sorted(want)}"
            print(f"PASS redis TLS resolves to {sorted(got) or 'none'} with aster_forge_redis/{choice}", flush=True)
        for choice in ("native-tls", "none"):
            result = cargo(path, "check", "--features", choice)
            assert result.returncode == 0, result.stderr
            print(f"PASS consumer builds with aster_forge_redis/{choice}", flush=True)
        result = cargo(path, "check", "--features", "both")
        assert result.returncode and "aster_forge_redis: features `rustls` and `native-tls`" in result.stderr, result.stderr
        print("PASS both backends fail with aster_forge_redis's compile error", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
