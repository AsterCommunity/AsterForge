#!/usr/bin/env python3
"""The Redis TLS backend is chosen once, on aster_forge_redis, whatever cache, events and config enable.

Builds an isolated consumer (outside the workspace, so workspace feature unification can't hide a
leak) that enables every Redis feature of aster_forge_cache, aster_forge_events and
aster_forge_config, and checks, for each choice on aster_forge_redis:

- `rustls-aws-lc-rs` / `rustls-ring`: redis-rs resolves to tokio-rustls-comp only, and rustls to
  that provider only;
- `native-tls`: tokio-native-tls-comp only, and no rustls;
- none: no TLS integration at all;
- two: the build fails with aster_forge_redis's compile error.

    test-redis-tls-selection.py [<package>]   (the package argument from the crate test plan is ignored)
"""

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ENV = dict(os.environ, CARGO_TARGET_DIR=os.environ.get("CARGO_TARGET_DIR", str(ROOT / "target")))
RUSTLS = "tokio-rustls-comp"
NATIVE = "tokio-native-tls-comp"
CHOICES = {
    "rustls-aws-lc-rs": ["rustls-aws-lc-rs"],
    "rustls-ring": ["rustls-ring"],
    "native-tls": ["native-tls"],
    "none": [],
    "two": ["rustls-aws-lc-rs", "native-tls"],
}


def consumer(directory: Path) -> Path:
    path = directory / "redis-tls-consumer"
    (path / "src").mkdir(parents=True)
    crate = lambda name: json.dumps(str(ROOT / "crates" / name))  # noqa: E731
    features = "\n".join(
        f"{name} = {json.dumps([f'aster_forge_redis/{f}' for f in chosen])}" for name, chosen in CHOICES.items()
    )
    (path / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "redis-tls-consumer"
version = "0.0.0"
edition = "2024"
[features]
{features}
[dependencies]
aster_forge_cache = {{ path = {crate("aster_forge_cache")}, default-features = false, features = ["redis", "runtime-component"] }}
aster_forge_events = {{ path = {crate("aster_forge_events")}, default-features = false, features = ["redis"] }}
aster_forge_config = {{ path = {crate("aster_forge_config")}, default-features = false, features = ["redis-pubsub"] }}
aster_forge_redis = {{ path = {crate("aster_forge_redis")}, default-features = false }}
""")
    (path / "src/main.rs").write_text(
        "fn main() {\n    let _ = aster_forge_redis::client(&aster_forge_redis::RedisEndpoint::Url(String::new()));\n}\n"
    )
    return path


def cargo(path: Path, *args: str) -> subprocess.CompletedProcess:
    command = ["cargo", *args, "--manifest-path", str(path / "Cargo.toml")]
    if os.environ.get("FORGE_FEATURE_TEST_OFFLINE"):
        command.append("--offline")
    return subprocess.run(command, env=ENV, text=True, capture_output=True)


def resolved(path: Path, choice: str) -> dict[str, set[str]]:
    """The features each package resolves to under `choice`."""
    result = cargo(path, "metadata", "--format-version", "1", "--features", choice)
    if result.returncode:
        raise SystemExit(result.stderr)
    metadata = json.loads(result.stdout)
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    return {
        package["name"]: set(nodes[package["id"]]["features"])
        for package in metadata["packages"]
        if package["id"] in nodes
    }


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="forge-redis-tls-") as directory:
        path = consumer(Path(directory))
        expected = {
            "rustls-aws-lc-rs": ({RUSTLS}, {"aws_lc_rs"}),
            "rustls-ring": ({RUSTLS}, {"ring"}),
            "native-tls": ({NATIVE}, None),
            "none": (set(), None),
            "two": ({RUSTLS, NATIVE}, {"aws_lc_rs"}),
        }
        for choice, (want, provider) in expected.items():
            features = resolved(path, choice)
            got = features["redis"] & {RUSTLS, NATIVE}
            assert got == want, f"{choice}: redis resolves {sorted(got)}, expected {sorted(want)}"
            if provider is None:
                assert "rustls" not in features, f"{choice}: rustls is in the graph"
            else:
                providers = features["rustls"] & {"aws_lc_rs", "ring"}
                assert providers == provider, (
                    f"{choice}: rustls resolves {sorted(providers)}, expected {sorted(provider)}"
                )
            print(f"PASS redis TLS resolves to {sorted(got) or 'none'} with aster_forge_redis/{choice}", flush=True)
        for choice in ("rustls-ring", "native-tls", "none"):
            result = cargo(path, "check", "--features", choice)
            assert result.returncode == 0, result.stderr
            print(f"PASS consumer builds with aster_forge_redis/{choice}", flush=True)
        result = cargo(path, "check", "--features", "two")
        assert (
            result.returncode
            and "aster_forge_redis: features `rustls-aws-lc-rs`, `rustls-ring` and `native-tls`" in result.stderr
        ), result.stderr
        print("PASS two backends fail with aster_forge_redis's compile error", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
