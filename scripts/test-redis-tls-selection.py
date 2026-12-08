#!/usr/bin/env python3
"""The Redis TLS backend is chosen once: by the default `redis-rustls` of cache, events and config,
or, with their defaults off, on aster_forge_redis (#166, #386).

Builds isolated consumers (outside the workspace, so workspace feature unification can't hide a
leak). The first enables every Redis feature of aster_forge_cache, aster_forge_events and
aster_forge_config with `default-features = false`, and checks, for each choice on
aster_forge_redis:

- `rustls-aws-lc-rs`: redis-rs resolves to tokio-rustls-comp only, and rustls to aws-lc-rs only;
- `native-tls`: tokio-native-tls-comp only, and no rustls;
- none: no TLS integration at all;
- two: the build fails with aster_forge_redis's compile error.

The second keeps the three crates' default features and has no aster_forge_redis line, as a
product does (#386): rustls with aws-lc-rs only, through `redis-rustls`. Each crate's default
alone is enough. Choosing native-tls on aster_forge_redis on top of those defaults fails with
aster_forge_redis's two-backend compile error.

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


DEFAULTS_CONSUMERS = {
    "cache": 'aster_forge_cache = {{ path = {cache}, features = ["redis"] }}',
    "events": 'aster_forge_events = {{ path = {events}, features = ["redis"] }}',
    "config": 'aster_forge_config = {{ path = {config}, features = ["redis-pubsub"] }}',
}


def defaults_consumer(directory: Path, crates: list[str]) -> Path:
    """A consumer of `crates` with their default features and no aster_forge_redis choice; its
    feature `native` selects native-tls on aster_forge_redis on top."""
    path = directory / f"redis-tls-defaults-{'-'.join(crates)}"
    (path / "src").mkdir(parents=True)
    paths = {name: json.dumps(str(ROOT / "crates" / f"aster_forge_{name}")) for name in DEFAULTS_CONSUMERS}
    dependencies = "\n".join(DEFAULTS_CONSUMERS[name].format(**paths) for name in crates)
    redis = json.dumps(str(ROOT / "crates" / "aster_forge_redis"))
    (path / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "redis-tls-defaults-consumer"
version = "0.0.0"
edition = "2024"
[features]
native = ["dep:aster_forge_redis", "aster_forge_redis/native-tls"]
[dependencies]
{dependencies}
aster_forge_redis = {{ path = {redis}, default-features = false, optional = true }}
""")
    (path / "src/main.rs").write_text("fn main() {}\n")
    return path


def cargo(path: Path, *args: str) -> subprocess.CompletedProcess:
    command = ["cargo", *args, "--manifest-path", str(path / "Cargo.toml")]
    if os.environ.get("FORGE_FEATURE_TEST_OFFLINE"):
        command.append("--offline")
    return subprocess.run(command, env=ENV, text=True, capture_output=True)


def resolved(path: Path, choice: str) -> dict[str, set[str]]:
    """The features each package resolves to under `choice` (none: the default features)."""
    result = cargo(path, "metadata", "--format-version", "1", *(["--features", choice] if choice else []))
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
        for choice in ("rustls-aws-lc-rs", "native-tls", "none"):
            result = cargo(path, "check", "--features", choice)
            assert result.returncode == 0, result.stderr
            print(f"PASS consumer builds with aster_forge_redis/{choice}", flush=True)
        result = cargo(path, "check", "--features", "two")
        assert (
            result.returncode and "aster_forge_redis: features `rustls-aws-lc-rs` and `native-tls`" in result.stderr
        ), result.stderr
        print("PASS two backends fail with aster_forge_redis's compile error", flush=True)
        for crates in (["cache"], ["events"], ["config"], ["cache", "events", "config"]):
            path = defaults_consumer(Path(directory), crates)
            features = resolved(path, "")
            got = features["redis"] & {RUSTLS, NATIVE}
            assert got == {RUSTLS}, f"defaults of {crates}: redis resolves {sorted(got)}"
            providers = features["rustls"] & {"aws_lc_rs", "ring"}
            assert providers == {"aws_lc_rs"}, f"defaults of {crates}: rustls resolves {sorted(providers)}"
            print(f"PASS the defaults of {', '.join(crates)} resolve redis TLS to rustls", flush=True)
        result = cargo(path, "check")
        assert result.returncode == 0, result.stderr
        print("PASS a consumer of the defaults builds", flush=True)
        result = cargo(path, "check", "--features", "native")
        assert (
            result.returncode and "aster_forge_redis: features `rustls-aws-lc-rs` and `native-tls`" in result.stderr
        ), result.stderr
        print("PASS native-tls on top of the defaults fails with aster_forge_redis's compile error", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
