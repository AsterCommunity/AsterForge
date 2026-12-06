"""The service template (`templates/aster-service-actix`) rendered as cargo-generate would.

cargo-generate renders every file with Liquid. CI renders them with `python-liquid` for a project
named `PROJECT_NAME`, each placeholder of `cargo-generate.toml` at its default, so a guard reads
the Rust or TOML a generated service gets. An unknown variable fails the render (StrictUndefined):
a new placeholder needs a default there.
"""

from __future__ import annotations

import tomllib
from pathlib import Path

from liquid import Environment, StrictUndefined

ROOT = Path(__file__).resolve().parents[2]
TEMPLATE = Path("templates/aster-service-actix")
PROJECT_NAME = "ci-service"

_ENVIRONMENT = Environment(undefined=StrictUndefined)


def variables(root: Path = ROOT) -> dict[str, str]:
    """cargo-generate's built-in project names and each placeholder's default (none in a tree
    without the template's `cargo-generate.toml`, such as a test fixture)."""
    path = root / TEMPLATE / "cargo-generate.toml"
    config = tomllib.loads(path.read_text(encoding="utf-8")) if path.is_file() else {}
    defaults = {name: str(spec["default"]) for name, spec in config.get("placeholders", {}).items()}
    return {"project-name": PROJECT_NAME, "crate_name": PROJECT_NAME.replace("-", "_"), **defaults}


def render(source: str, root: Path = ROOT) -> str:
    """`source`, a template file's text, as the generated project gets it."""
    return _ENVIRONMENT.parse(source, globals=variables(root)).render()
